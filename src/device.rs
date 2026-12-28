// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Disks and volumes: the devices an attached virtual disk shows up as.

use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FindFirstVolumeW, FindNextVolumeW,
    FindVolumeClose, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, IOCTL_VOLUME_OFFLINE,
    IOCTL_VOLUME_ONLINE, PARTITION_BASIC_DATA_GUID, PARTITION_MSFT_RESERVED_GUID,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_DISK, DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_READ_ONLY, DISK_GROW_PARTITION,
    DRIVE_LAYOUT_INFORMATION_EX, FSCTL_EXTEND_VOLUME, FSCTL_GET_NTFS_VOLUME_DATA,
    GET_LENGTH_INFORMATION, GPT_BASIC_DATA_ATTRIBUTE_NO_DRIVE_LETTER, IOCTL_DISK_CREATE_DISK,
    IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_GROW_PARTITION,
    IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, IOCTL_DISK_UPDATE_PROPERTIES,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, NTFS_VOLUME_DATA_BUFFER, PARTITION_INFORMATION_EX,
    PARTITION_STYLE_GPT, SET_DISK_ATTRIBUTES, STORAGE_DEVICE_NUMBER, VOLUME_DISK_EXTENTS,
};
use winerror_rs::{Error, HResult, Result, codes};
use winutils_rs::guid::Guid;
use winutils_rs::wide;

use crate::disk::VirtualDisk;
use crate::flags::{AttachFlags, DependencyQuery};
use crate::format::{FormatOptions, format_volume};
use crate::info::storage_dependencies;
use crate::ioctl::{self, NONE_IN, NONE_OUT, READ_WRITE, open_device};
use crate::notify::{DeviceNotification, VOLUME_INTERFACE};
use crate::sys::{aligned_buffer, from_guid, guid};

/// The size of the Microsoft reserved partition [`Disk::format`] creates.
const RESERVED_PARTITION_BYTES: i64 = 128 << 20;
/// Where [`Disk::format`] starts the first partition.
const FIRST_PARTITION_OFFSET: i64 = 1 << 20;

/// An open disk device, such as `\\.\PhysicalDrive2`. The handle closes on
/// drop.
///
/// Get one for an attached virtual disk with
/// [`VirtualDisk::disk`](crate::VirtualDisk::disk).
///
/// ```no_run
/// # fn main() -> winerror_rs::Result<()> {
/// use std::time::Duration;
/// use virtdisk_rs::{AttachFlags, VirtualDisk};
///
/// let vhd = VirtualDisk::create("data.vhdx").size(4 << 30).create()?;
/// vhd.attach().flags(AttachFlags::NO_DRIVE_LETTER).attach()?;
/// let disk = vhd.disk()?;
/// let formatted = disk.format("NTFS")?;
/// println!("formatted {}", formatted.volume_path);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Disk {
    handle: OwnedHandle,
}

impl AsHandle for Disk {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}

impl From<Disk> for OwnedHandle {
    fn from(disk: Disk) -> Self {
        disk.handle
    }
}

/// A volume [`Disk::format`] created.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FormattedVolume {
    /// The volume's path, `\\?\Volume{..}` without a trailing backslash.
    pub volume_path: String,
    /// The GPT disk ID.
    pub disk_id: Guid,
    /// The GPT ID of the data partition.
    pub partition_id: Guid,
}

/// A partition of a GPT disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Partition {
    /// The partition number, from 1.
    pub number: u32,
    /// Where the partition starts, in bytes.
    pub offset: u64,
    /// The partition's size in bytes.
    pub length: u64,
    /// The partition type, such as [`Partition::BASIC_DATA`].
    pub partition_type: Guid,
    /// The partition's unique ID.
    pub id: Guid,
    /// The GPT attribute bits.
    pub attributes: u64,
}

impl Partition {
    /// A basic data partition (`PARTITION_BASIC_DATA_GUID`).
    pub const BASIC_DATA: Guid = from_guid(PARTITION_BASIC_DATA_GUID);
    /// The Microsoft reserved partition (`PARTITION_MSFT_RESERVED_GUID`).
    pub const MICROSOFT_RESERVED: Guid = from_guid(PARTITION_MSFT_RESERVED_GUID);
}

/// The partitions of a GPT disk.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GptLayout {
    /// The GPT disk ID.
    pub disk_id: Guid,
    /// The first byte partitions may use.
    pub usable_offset: u64,
    /// How many bytes from `usable_offset` partitions may use.
    pub usable_length: u64,
    /// The partitions.
    pub partitions: Vec<Partition>,
}

impl Disk {
    /// Opens a disk by path: a device path such as `\\.\PhysicalDrive2` or
    /// `\\?\scsi#disk&..`, for reading and writing.
    pub fn open(path: &str) -> Result<Self> {
        Ok(Self {
            handle: open_device(
                path,
                READ_WRITE,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING,
            )?,
        })
    }

    /// Wraps an open disk handle.
    pub fn from_handle(handle: OwnedHandle) -> Self {
        Self { handle }
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// The disk's size in bytes (`IOCTL_DISK_GET_LENGTH_INFO`).
    pub fn length(&self) -> Result<u64> {
        // SAFETY: the IOCTL returns a GET_LENGTH_INFORMATION.
        let info: GET_LENGTH_INFORMATION =
            unsafe { ioctl::query(self.raw(), IOCTL_DISK_GET_LENGTH_INFO) }?;
        Ok(info.Length as u64)
    }

    /// The disk number, as in `\\.\PhysicalDrive<number>`.
    pub fn number(&self) -> Result<u32> {
        // SAFETY: the IOCTL returns a STORAGE_DEVICE_NUMBER.
        let number: STORAGE_DEVICE_NUMBER =
            unsafe { ioctl::query(self.raw(), IOCTL_STORAGE_GET_DEVICE_NUMBER) }?;
        Ok(number.DeviceNumber)
    }

    /// Brings the disk online and makes it writable, for this boot only, so
    /// its volumes show up.
    pub fn set_online(&self) -> Result<()> {
        let attributes = SET_DISK_ATTRIBUTES {
            Version: size_of::<SET_DISK_ATTRIBUTES>() as u32,
            Persist: 0,
            Reserved1: [0; 3],
            Attributes: 0,
            AttributesMask: DISK_ATTRIBUTE_OFFLINE | DISK_ATTRIBUTE_READ_ONLY,
            Reserved2: [0; 4],
        };
        // SAFETY: the IOCTL takes a SET_DISK_ATTRIBUTES.
        unsafe { ioctl::send(self.raw(), IOCTL_DISK_SET_DISK_ATTRIBUTES, &attributes) }
    }

    /// The paths (`\\?\Volume{..}`, without a trailing backslash) of the
    /// volumes on this disk.
    pub fn volumes(&self) -> Result<Vec<String>> {
        let number = self.number()?;
        let mut volumes = Vec::new();
        for volume in all_volumes()? {
            let Ok(device) = open_device(&volume, 0, FILE_ATTRIBUTE_NORMAL) else {
                continue;
            };
            // SAFETY: the IOCTL returns a VOLUME_DISK_EXTENTS. One extent is
            // enough to tell which disk a simple volume is on; spanned
            // volumes fail with ERROR_MORE_DATA and are skipped.
            let extents: Result<VOLUME_DISK_EXTENTS> = unsafe {
                ioctl::query(device.as_raw_handle(), IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS)
            };
            let on_disk = extents.is_ok_and(|extents| {
                extents.NumberOfDiskExtents >= 1 && extents.Extents[0].DiskNumber == number
            });
            if on_disk {
                volumes.push(volume);
            }
        }
        Ok(volumes)
    }

    /// Waits up to `timeout` for a volume on this disk to show up and
    /// returns its path.
    ///
    /// Every few seconds it brings the disk online again, because the
    /// partition manager can leave a newly attached disk offline when its
    /// signature conflicts with another disk's.
    pub fn wait_for_volume(&self, timeout: Duration) -> Result<String> {
        const RETRY: Duration = Duration::from_secs(5);
        let (sender, arrivals) = mpsc::channel();
        let _registration =
            DeviceNotification::device_interfaces(VOLUME_INTERFACE, move |event| {
                if event.arrived {
                    let _ = sender.send(());
                }
            })?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(volume) = self.volumes()?.into_iter().next() {
                return Ok(volume);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::with_detail(
                    codes::ERROR_TIMEOUT,
                    "no volume showed up on the disk",
                ));
            }
            self.set_online()?;
            let _ = arrivals.recv_timeout(left.min(RETRY));
        }
    }

    /// The disk's GPT partitions (`IOCTL_DISK_GET_DRIVE_LAYOUT_EX`).
    ///
    /// Fails with `E_INVALIDARG` if the disk isn't GPT.
    pub fn gpt_layout(&self) -> Result<GptLayout> {
        let buffer = self.layout_buffer()?;
        // SAFETY: the buffer holds a DRIVE_LAYOUT_INFORMATION_EX followed by
        // its partition entries.
        unsafe {
            let layout = buffer.as_ptr().cast::<DRIVE_LAYOUT_INFORMATION_EX>();
            if (*layout).PartitionStyle != PARTITION_STYLE_GPT as u32 {
                return Err(Error::with_detail(
                    codes::E_INVALIDARG,
                    "the disk isn't GPT",
                ));
            }
            let gpt = (*layout).Anonymous.Gpt;
            let entries = core::slice::from_raw_parts(
                core::ptr::addr_of!((*layout).PartitionEntry).cast::<PARTITION_INFORMATION_EX>(),
                (*layout).PartitionCount as usize,
            );
            Ok(GptLayout {
                disk_id: from_guid(gpt.DiskId),
                usable_offset: gpt.StartingUsableOffset as u64,
                usable_length: gpt.UsableLength as u64,
                partitions: entries
                    .iter()
                    .filter(|entry| entry.PartitionStyle == PARTITION_STYLE_GPT)
                    .map(|entry| Partition {
                        number: entry.PartitionNumber,
                        offset: entry.StartingOffset as u64,
                        length: entry.PartitionLength as u64,
                        partition_type: from_guid(entry.Anonymous.Gpt.PartitionType),
                        id: from_guid(entry.Anonymous.Gpt.PartitionId),
                        attributes: entry.Anonymous.Gpt.Attributes,
                    })
                    .collect(),
            })
        }
    }

    fn layout_buffer(&self) -> Result<Vec<u64>> {
        let mut bytes =
            size_of::<DRIVE_LAYOUT_INFORMATION_EX>() + 16 * size_of::<PARTITION_INFORMATION_EX>();
        loop {
            let mut buffer = aligned_buffer(bytes);
            let output = (buffer.as_mut_ptr().cast(), buffer.len() * 8);
            // SAFETY: the buffer is aligned and writable for its length.
            match unsafe { ioctl::raw(self.raw(), IOCTL_DISK_GET_DRIVE_LAYOUT_EX, NONE_IN, output) }
            {
                Ok(_) => return Ok(buffer),
                Err(error)
                    if error.code() == codes::ERROR_INSUFFICIENT_BUFFER && bytes < 1 << 20 =>
                {
                    bytes *= 4;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Initializes the disk as GPT with a 128 MB Microsoft reserved partition
    /// and one basic data partition, without a drive letter, over the rest.
    /// Returns the GPT disk ID and the data partition, which shows up as a volume once the disk
    /// is online.
    ///
    /// This erases the disk's partition table.
    pub fn create_data_partition(&self) -> Result<(Guid, Partition)> {
        let create = CREATE_DISK {
            PartitionStyle: PARTITION_STYLE_GPT,
            // SAFETY: zero is valid for every field of the union.
            Anonymous: unsafe { core::mem::zeroed() },
        };
        // SAFETY: the IOCTL takes a CREATE_DISK.
        unsafe { ioctl::send(self.raw(), IOCTL_DISK_CREATE_DISK, &create) }?;

        let mut buffer = self.layout_buffer()?;
        let partition_id = Guid::new()?;
        let needed =
            size_of::<DRIVE_LAYOUT_INFORMATION_EX>() + size_of::<PARTITION_INFORMATION_EX>();
        if buffer.len() * 8 < needed {
            buffer.resize(needed.div_ceil(8), 0);
        }
        // SAFETY: the buffer holds a GPT layout and has room for two entries.
        let disk_id = unsafe {
            let layout = buffer.as_mut_ptr().cast::<DRIVE_LAYOUT_INFORMATION_EX>();
            let gpt = (*layout).Anonymous.Gpt;
            let end = gpt.StartingUsableOffset + gpt.UsableLength;
            let entries = core::ptr::addr_of_mut!((*layout).PartitionEntry)
                .cast::<PARTITION_INFORMATION_EX>();
            let entry = |offset: i64, length: i64, kind, id, attributes| {
                let mut entry: PARTITION_INFORMATION_EX = core::mem::zeroed();
                entry.PartitionStyle = PARTITION_STYLE_GPT;
                entry.StartingOffset = offset;
                entry.PartitionLength = length;
                entry.RewritePartition = 1;
                entry.Anonymous.Gpt.PartitionType = kind;
                entry.Anonymous.Gpt.PartitionId = id;
                entry.Anonymous.Gpt.Attributes = attributes;
                entry
            };
            let data_offset = FIRST_PARTITION_OFFSET + RESERVED_PARTITION_BYTES;
            if end <= data_offset {
                return Err(Error::with_detail(
                    codes::E_INVALIDARG,
                    "the disk is too small",
                ));
            }
            entries.write(entry(
                FIRST_PARTITION_OFFSET,
                RESERVED_PARTITION_BYTES,
                PARTITION_MSFT_RESERVED_GUID,
                guid(Guid::new()?),
                0,
            ));
            entries.add(1).write(entry(
                data_offset,
                end - data_offset,
                PARTITION_BASIC_DATA_GUID,
                guid(partition_id),
                GPT_BASIC_DATA_ATTRIBUTE_NO_DRIVE_LETTER,
            ));
            (*layout).PartitionCount = 2;
            from_guid(gpt.DiskId)
        };
        let input = (buffer.as_ptr().cast(), needed);
        // SAFETY: the buffer holds the layout with its two entries.
        unsafe { ioctl::raw(self.raw(), IOCTL_DISK_SET_DRIVE_LAYOUT_EX, input, NONE_OUT) }?;
        // Read the layout back for the partition number Windows assigned.
        let data = self
            .gpt_layout()?
            .partitions
            .into_iter()
            .find(|partition| partition.id == partition_id)
            .ok_or_else(|| {
                Error::with_detail(
                    codes::ERROR_NOT_FOUND,
                    "the new partition isn't in the layout",
                )
            })?;
        Ok((disk_id, data))
    }

    /// Partitions the disk with [`create_data_partition`](Self::create_data_partition),
    /// waits up to a minute for the volume and formats it with
    /// `file_system` (such as `"NTFS"`).
    ///
    /// This erases the disk. Needs administrator rights.
    pub fn format(&self, file_system: &str) -> Result<FormattedVolume> {
        self.format_with(&FormatOptions::new(file_system))
    }

    /// [`format`](Self::format) with more options.
    pub fn format_with(&self, options: &FormatOptions) -> Result<FormattedVolume> {
        let (disk_id, partition) = self.create_data_partition()?;
        let volume_path = self.wait_for_volume(Duration::from_secs(60))?;
        format_volume(&volume_path, options)?;
        Ok(FormattedVolume {
            volume_path,
            disk_id,
            partition_id: partition.id,
        })
    }

    /// Grows the last basic data partition over any free space after it, and
    /// its NTFS file system with it. Returns `false` if there was nothing to
    /// grow.
    ///
    /// Call it after growing the disk, for example with
    /// [`VirtualDisk::resize`](crate::VirtualDisk::resize).
    pub fn expand_volume(&self) -> Result<bool> {
        let layout = self.gpt_layout()?;
        let Some(partition) = layout
            .partitions
            .iter()
            .filter(|p| p.partition_type == Partition::BASIC_DATA)
            .max_by_key(|p| p.offset)
            .copied()
        else {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "the disk has no data partition",
            ));
        };
        let end = partition.offset + partition.length;
        let usable_end = layout.usable_offset + layout.usable_length;
        let mut length = partition.length;
        if end < usable_end {
            let grow = DISK_GROW_PARTITION {
                PartitionNumber: partition.number,
                BytesToGrow: (usable_end - end) as i64,
            };
            // SAFETY: the IOCTL takes a DISK_GROW_PARTITION.
            unsafe { ioctl::send(self.raw(), IOCTL_DISK_GROW_PARTITION, &grow) }?;
            // SAFETY: the IOCTL takes no buffers.
            unsafe { ioctl::raw(self.raw(), IOCTL_DISK_UPDATE_PROPERTIES, NONE_IN, NONE_OUT) }?;
            length += usable_end - end;
        }
        let volume_path = self.wait_for_volume(Duration::from_secs(60))?;
        let volume = Volume::open(&volume_path)?;
        let ntfs = volume.ntfs_info()?;
        let sectors = length / u64::from(ntfs.bytes_per_sector);
        let sectors_per_cluster = u64::from(ntfs.bytes_per_cluster / ntfs.bytes_per_sector);
        // NTFS can end up a sector short of what it was asked for, so only
        // extend when at least a cluster is left.
        if sectors < ntfs.total_sectors + sectors_per_cluster {
            return Ok(false);
        }
        volume.extend(sectors)?;
        Ok(true)
    }
}

/// An open volume, such as `\\?\Volume{..}` or `\\.\C:`. The handle closes
/// on drop.
#[derive(Debug)]
pub struct Volume {
    handle: OwnedHandle,
}

impl AsHandle for Volume {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}

impl From<Volume> for OwnedHandle {
    fn from(volume: Volume) -> Self {
        volume.handle
    }
}

/// NTFS details of a volume (`NTFS_VOLUME_DATA_BUFFER`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NtfsInfo {
    /// The volume serial number.
    pub serial_number: u64,
    /// The volume's size in sectors.
    pub total_sectors: u64,
    /// The volume's size in clusters.
    pub total_clusters: u64,
    /// The free clusters.
    pub free_clusters: u64,
    /// The reserved clusters.
    pub reserved_clusters: u64,
    /// Bytes per sector.
    pub bytes_per_sector: u32,
    /// Bytes per cluster.
    pub bytes_per_cluster: u32,
    /// Bytes per file record segment.
    pub bytes_per_file_record_segment: u32,
    /// Clusters per file record segment.
    pub clusters_per_file_record_segment: u32,
    /// The MFT's valid data length in bytes.
    pub mft_valid_data_length: u64,
    /// The first cluster of the MFT.
    pub mft_start_lcn: u64,
    /// The first cluster of the MFT mirror.
    pub mft2_start_lcn: u64,
    /// The first cluster of the MFT zone.
    pub mft_zone_start: u64,
    /// The cluster after the MFT zone.
    pub mft_zone_end: u64,
}

impl Volume {
    /// Opens a volume for reading and writing. A trailing backslash is
    /// ignored.
    pub fn open(path: &str) -> Result<Self> {
        Ok(Self {
            handle: open_device(path, READ_WRITE, FILE_ATTRIBUTE_NORMAL)?,
        })
    }

    /// Wraps an open volume handle.
    pub fn from_handle(handle: OwnedHandle) -> Self {
        Self { handle }
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// The volume's size in bytes (`IOCTL_DISK_GET_LENGTH_INFO`).
    pub fn length(&self) -> Result<u64> {
        // SAFETY: the IOCTL returns a GET_LENGTH_INFORMATION.
        let info: GET_LENGTH_INFORMATION =
            unsafe { ioctl::query(self.raw(), IOCTL_DISK_GET_LENGTH_INFO) }?;
        Ok(info.Length as u64)
    }

    /// NTFS details (`FSCTL_GET_NTFS_VOLUME_DATA`). Fails on other file
    /// systems.
    pub fn ntfs_info(&self) -> Result<NtfsInfo> {
        // SAFETY: the FSCTL returns an NTFS_VOLUME_DATA_BUFFER (and an
        // optional extended part, which isn't asked for).
        let data: NTFS_VOLUME_DATA_BUFFER =
            unsafe { ioctl::query(self.raw(), FSCTL_GET_NTFS_VOLUME_DATA) }?;
        Ok(NtfsInfo {
            serial_number: data.VolumeSerialNumber as u64,
            total_sectors: data.NumberSectors as u64,
            total_clusters: data.TotalClusters as u64,
            free_clusters: data.FreeClusters as u64,
            reserved_clusters: data.TotalReserved as u64,
            bytes_per_sector: data.BytesPerSector,
            bytes_per_cluster: data.BytesPerCluster,
            bytes_per_file_record_segment: data.BytesPerFileRecordSegment,
            clusters_per_file_record_segment: data.ClustersPerFileRecordSegment,
            mft_valid_data_length: data.MftValidDataLength as u64,
            mft_start_lcn: data.MftStartLcn as u64,
            mft2_start_lcn: data.Mft2StartLcn as u64,
            mft_zone_start: data.MftZoneStart as u64,
            mft_zone_end: data.MftZoneEnd as u64,
        })
    }

    /// Grows the file system to `sectors` sectors (`FSCTL_EXTEND_VOLUME`).
    /// The partition must already be that large.
    pub fn extend(&self, sectors: u64) -> Result<()> {
        let sectors = sectors as i64;
        // SAFETY: the FSCTL takes the new sector count as a 64-bit integer.
        unsafe { ioctl::send(self.raw(), FSCTL_EXTEND_VOLUME, &sectors) }
    }

    /// Takes the volume offline and back online, which mounts its file
    /// system when automount is off (`mountvol /N`).
    pub fn remount(&self) -> Result<()> {
        // SAFETY: neither IOCTL takes buffers.
        unsafe {
            ioctl::raw(self.raw(), IOCTL_VOLUME_OFFLINE, NONE_IN, NONE_OUT)?;
            ioctl::raw(self.raw(), IOCTL_VOLUME_ONLINE, NONE_IN, NONE_OUT)?;
        }
        Ok(())
    }
}

/// The paths of every volume in the system (`\\?\Volume{..}`, without a
/// trailing backslash).
pub fn all_volumes() -> Result<Vec<String>> {
    let mut name = [0u16; 64];
    // SAFETY: the buffer is writable for its length.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return Err(Error::from_last_error());
    }
    struct Find(HANDLE);
    impl Drop for Find {
        fn drop(&mut self) {
            // SAFETY: the handle came from FindFirstVolumeW.
            unsafe { FindVolumeClose(self.0) };
        }
    }
    let find = Find(find);
    let mut volumes = Vec::new();
    loop {
        let volume = wide::from_wide_lossy(&name);
        volumes.push(volume.trim_end_matches('\\').to_owned());
        // SAFETY: the handle is open and the buffer is writable.
        if unsafe { FindNextVolumeW(find.0, name.as_mut_ptr(), name.len() as u32) } == 0 {
            let error = Error::from_last_error();
            if error.code() == HResult::from_win32(ERROR_NO_MORE_FILES) {
                return Ok(volumes);
            }
            return Err(error);
        }
    }
}

// Storage IOCTLs for virtual disks that windows-sys doesn't define.
const IOCTL_STORAGE_SURFACE_VIRTUAL_DISK: u32 = 0x002D_191C;
const IOCTL_STORAGE_SET_SURFACE_CACHE_POLICY: u32 = 0x002D_1A10;

/// How the host caches writes to an attached virtual disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CacheMode(pub u16);

impl CacheMode {
    /// Honor every flush, but cache VHDX metadata. The default.
    pub const CACHE_METADATA: Self = Self(0);
    /// Ignore flushes. Only for disks that are thrown away after a crash,
    /// such as one being set up.
    pub const DISABLE_FLUSHING: Self = Self(4);
}

#[repr(C)]
struct SurfaceRequest {
    request_level: u32,
    flags: u32,
    provider_flags: u32,
    security_descriptor_offset: u32,
    security_descriptor_length: u32,
    internal_reserved_flags: u16,
    cache_mode: u16,
    qos_flow_id: windows_sys::core::GUID,
    restricted_offset: u64,
    restricted_length: u64,
}

#[repr(C)]
struct CachePolicyRequest {
    request_level: u32,
    cache_mode: u16,
}

impl VirtualDisk {
    /// Opens the disk device of this attached virtual disk.
    pub fn disk(&self) -> Result<Disk> {
        let path = self.physical_path()?;
        Disk::open(&path.to_string_lossy())
    }

    /// Attaches the disk with a cache mode, which
    /// [`attach`](Self::attach) can't set, then brings it online. Takes
    /// `SeManageVolumePrivilege`, so it needs administrator rights.
    ///
    /// This uses `IOCTL_STORAGE_SURFACE_VIRTUAL_DISK`, which Windows doesn't
    /// document.
    pub fn attach_with_cache_mode(&self, flags: AttachFlags, cache_mode: CacheMode) -> Result<()> {
        let request = SurfaceRequest {
            request_level: 1,
            flags: flags.bits(),
            provider_flags: 0,
            security_descriptor_offset: 0,
            security_descriptor_length: 0,
            internal_reserved_flags: 0,
            cache_mode: cache_mode.0,
            qos_flow_id: guid(Guid::NIL),
            restricted_offset: 0,
            restricted_length: 0,
        };
        {
            let _privilege = winutils_rs::security::Privilege::enable("SeManageVolumePrivilege")?;
            // SAFETY: the IOCTL takes this request.
            unsafe {
                ioctl::send(
                    self.as_handle().as_raw_handle(),
                    IOCTL_STORAGE_SURFACE_VIRTUAL_DISK,
                    &request,
                )
            }?;
        }
        if let Err(error) = self.disk().and_then(|disk| disk.set_online()) {
            let _ = self.detach();
            return Err(error);
        }
        Ok(())
    }

    /// Changes the cache mode of the attached disk.
    ///
    /// This uses `IOCTL_STORAGE_SET_SURFACE_CACHE_POLICY`, which Windows
    /// doesn't document.
    pub fn set_cache_mode(&self, cache_mode: CacheMode) -> Result<()> {
        let request = CachePolicyRequest {
            request_level: 1,
            cache_mode: cache_mode.0,
        };
        // SAFETY: the IOCTL takes this request.
        unsafe {
            ioctl::send(
                self.as_handle().as_raw_handle(),
                IOCTL_STORAGE_SET_SURFACE_CACHE_POLICY,
                &request,
            )
        }
    }
}

/// The virtual disk file behind the volume that holds `path`, a file or a
/// volume path such as `\\?\Volume{..}\`. Returns `None` if the volume
/// isn't on a virtual disk.
pub fn backing_virtual_disk(path: impl AsRef<Path>) -> Result<Option<PathBuf>> {
    let path = path.as_ref();
    let handle = open_device(&path.to_string_lossy(), 0, FILE_ATTRIBUTE_NORMAL).or_else(|_| {
        // A directory, such as a volume root, needs backup semantics.
        open_device(
            &path.to_string_lossy(),
            0,
            FILE_ATTRIBUTE_NORMAL
                | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
        )
    })?;
    let dependencies = match storage_dependencies(handle.as_handle(), DependencyQuery::HOST_VOLUMES)
    {
        Ok(dependencies) => dependencies,
        Err(error) if error.code() == codes::ERROR_VIRTDISK_NOT_VIRTUAL_DISK => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(dependencies.first().map(|dependency| {
        let mut file = PathBuf::from(&dependency.host_volume_name);
        file.push(
            dependency
                .dependent_volume_relative_path
                .trim_start_matches('\\'),
        );
        file
    }))
}
