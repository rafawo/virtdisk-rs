// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Disks and volumes: the devices an attached virtual disk shows up as.

use core::mem::offset_of;
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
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
    CREATE_DISK, CREATE_DISK_0, CREATE_DISK_GPT, DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_READ_ONLY,
    DISK_EXTENT, DISK_GROW_PARTITION, DRIVE_LAYOUT_INFORMATION_EX, FSCTL_EXTEND_VOLUME,
    FSCTL_GET_NTFS_VOLUME_DATA, GET_LENGTH_INFORMATION, GPT_BASIC_DATA_ATTRIBUTE_NO_DRIVE_LETTER,
    IOCTL_DISK_CREATE_DISK, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_GET_LENGTH_INFO,
    IOCTL_DISK_GROW_PARTITION, IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_DISK_SET_DRIVE_LAYOUT_EX,
    IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_GET_DEVICE_NUMBER, NTFS_VOLUME_DATA_BUFFER,
    PARTITION_INFORMATION_EX, PARTITION_INFORMATION_EX_0, PARTITION_INFORMATION_GPT,
    PARTITION_STYLE_GPT, SET_DISK_ATTRIBUTES, STORAGE_DEVICE_NUMBER, VOLUME_DISK_EXTENTS,
};
use winerror_rs::{Error, HResult, Result, codes};
use winutils_rs::guid::Guid;
use winutils_rs::wide;

use crate::disk::VirtualDisk;
use crate::flags::{AttachFlags, DependencyFlags, DependencyQuery};
use crate::format::{FormatOptions, format_volume};
use crate::info::storage_dependencies;
use crate::ioctl::{self, NONE_IN, NONE_OUT, READ_WRITE, open_device, open_file};
use crate::notify::{DeviceNotification, VOLUME_INTERFACE};
use crate::sys::{aligned_buffer, from_guid, guid};

/// The size of the Microsoft reserved partition [`Disk::format`] creates.
const RESERVED_PARTITION_BYTES: u64 = 128 << 20;
/// Where [`Disk::format`] starts the first partition.
const FIRST_PARTITION_OFFSET: u64 = 1 << 20;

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
    pub(crate) handle: OwnedHandle,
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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Partition {
    /// The partition number, from 1. Windows picks it.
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
    /// The partition's name: up to 36 UTF-16 units, and often empty.
    pub name: String,
}

impl Partition {
    /// A basic data partition (`PARTITION_BASIC_DATA_GUID`).
    pub const BASIC_DATA: Guid = from_guid(PARTITION_BASIC_DATA_GUID);
    /// The Microsoft reserved partition (`PARTITION_MSFT_RESERVED_GUID`).
    pub const MICROSOFT_RESERVED: Guid = from_guid(PARTITION_MSFT_RESERVED_GUID);

    /// A partition of `length` bytes at `offset`, for
    /// [`Disk::set_partitions`]. It gets a new unique ID, no attributes and no
    /// name.
    pub fn new(partition_type: Guid, offset: u64, length: u64) -> Result<Self> {
        Ok(Self {
            number: 0,
            offset,
            length,
            partition_type,
            id: Guid::new()?,
            attributes: 0,
            name: String::new(),
        })
    }

    fn from_entry(entry: &PARTITION_INFORMATION_EX) -> Option<Self> {
        if entry.PartitionStyle != PARTITION_STYLE_GPT {
            return None;
        }
        // SAFETY: the style says which field of the union is filled.
        let gpt = unsafe { &entry.Anonymous.Gpt };
        Some(Self {
            number: entry.PartitionNumber,
            offset: entry.StartingOffset as u64,
            length: entry.PartitionLength as u64,
            partition_type: from_guid(gpt.PartitionType),
            id: from_guid(gpt.PartitionId),
            attributes: gpt.Attributes,
            name: wide::from_wide_lossy(&gpt.Name),
        })
    }

    fn entry(&self) -> Result<PARTITION_INFORMATION_EX> {
        let mut gpt = PARTITION_INFORMATION_GPT {
            PartitionType: guid(self.partition_type),
            PartitionId: guid(self.id),
            Attributes: self.attributes,
            ..Default::default()
        };
        let name: Vec<u16> = self.name.encode_utf16().collect();
        let Some(space) = gpt.Name.get_mut(..name.len()) else {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                format!("the partition name {:?} is too long", self.name),
            ));
        };
        space.copy_from_slice(&name);
        let too_far = |_| Error::with_detail(codes::E_INVALIDARG, "the partition is too far away");
        Ok(PARTITION_INFORMATION_EX {
            PartitionStyle: PARTITION_STYLE_GPT,
            StartingOffset: self.offset.try_into().map_err(too_far)?,
            PartitionLength: self.length.try_into().map_err(too_far)?,
            RewritePartition: 1,
            Anonymous: PARTITION_INFORMATION_EX_0 { Gpt: gpt },
            ..Default::default()
        })
    }
}

fn not_gpt() -> Error {
    Error::with_detail(codes::E_INVALIDARG, "the disk isn't GPT")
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
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            handle: open_device(
                path.as_ref(),
                READ_WRITE,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING,
            )?,
        })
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
    /// volumes on this disk, also of those that go over several disks.
    pub fn volumes(&self) -> Result<Vec<String>> {
        self.volumes_where(|_| true)
    }

    /// The path of the volume on `partition`, or `None` if it doesn't show up as
    /// one.
    pub fn volume_on(&self, partition: &Partition) -> Result<Option<String>> {
        let volumes = self.volumes_where(|extent| extent.offset == partition.offset)?;
        Ok(volumes.into_iter().next())
    }

    /// The volumes with a part of this disk that `matches`.
    fn volumes_where(&self, matches: impl Fn(&VolumeExtent) -> bool) -> Result<Vec<String>> {
        let number = self.number()?;
        let mut volumes = all_volumes()?;
        volumes.retain(|volume| {
            // Volumes that can't be opened, or are on no disk, such as those of
            // CD-ROM drives, aren't on this one.
            open_device(volume.as_ref(), 0, FILE_ATTRIBUTE_NORMAL)
                .and_then(|device| extents(device.as_raw_handle()))
                .unwrap_or_default()
                .iter()
                .any(|extent| extent.disk_number == number && matches(extent))
        });
        Ok(volumes)
    }

    /// Waits up to `timeout` for a volume on this disk to show up and
    /// returns its path. If the disk has several, it's any of them:
    /// [`wait_for_volume_on`](Self::wait_for_volume_on) waits for the one on a
    /// given partition.
    ///
    /// Every few seconds it brings the disk online again, because the
    /// partition manager can leave a newly attached disk offline when its
    /// signature conflicts with another disk's.
    pub fn wait_for_volume(&self, timeout: Duration) -> Result<String> {
        self.wait_for(timeout, || Ok(self.volumes()?.into_iter().next()))
    }

    /// Like [`wait_for_volume`](Self::wait_for_volume), for the volume on
    /// `partition`.
    pub fn wait_for_volume_on(&self, partition: &Partition, timeout: Duration) -> Result<String> {
        self.wait_for(timeout, || self.volume_on(partition))
    }

    fn wait_for(
        &self,
        timeout: Duration,
        find: impl Fn() -> Result<Option<String>>,
    ) -> Result<String> {
        const RETRY: Duration = Duration::from_secs(5);
        let (sender, arrivals) = mpsc::channel();
        let _registration =
            DeviceNotification::device_interfaces(VOLUME_INTERFACE, move |event| {
                if event.arrived {
                    let _ = sender.send(());
                }
            })?;
        let start = Instant::now();
        loop {
            if let Some(volume) = find()? {
                return Ok(volume);
            }
            let left = timeout.saturating_sub(start.elapsed());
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
        let layout = buffer.as_ptr().cast::<DRIVE_LAYOUT_INFORMATION_EX>();
        // SAFETY: the buffer holds a DRIVE_LAYOUT_INFORMATION_EX followed by
        // its partition entries.
        let (gpt, entries) = unsafe {
            if (*layout).PartitionStyle != PARTITION_STYLE_GPT as u32 {
                return Err(not_gpt());
            }
            let first = (&raw const (*layout).PartitionEntry).cast::<PARTITION_INFORMATION_EX>();
            let count = (*layout).PartitionCount as usize;
            (
                (*layout).Anonymous.Gpt,
                core::slice::from_raw_parts(first, count),
            )
        };
        Ok(GptLayout {
            disk_id: from_guid(gpt.DiskId),
            usable_offset: gpt.StartingUsableOffset as u64,
            usable_length: gpt.UsableLength as u64,
            partitions: entries.iter().filter_map(Partition::from_entry).collect(),
        })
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

    /// Makes this a GPT disk without partitions, with this disk ID or a new
    /// one, and returns its layout.
    ///
    /// This erases the disk's partition table.
    pub fn initialize_gpt(&self, disk_id: Option<Guid>) -> Result<GptLayout> {
        let create = CREATE_DISK {
            PartitionStyle: PARTITION_STYLE_GPT,
            Anonymous: CREATE_DISK_0 {
                Gpt: CREATE_DISK_GPT {
                    // Windows makes one up for a nil ID.
                    DiskId: guid(disk_id.unwrap_or(Guid::NIL)),
                    MaxPartitionCount: 0,
                },
            },
        };
        // SAFETY: the IOCTL takes a CREATE_DISK.
        unsafe { ioctl::send(self.raw(), IOCTL_DISK_CREATE_DISK, &create) }?;
        self.gpt_layout()
    }

    /// Replaces the partitions of a GPT disk, and returns the layout that
    /// Windows made of them, where each has its number.
    ///
    /// A partition that keeps its ID, offset and length keeps its data. The
    /// numbers in `partitions` don't matter.
    pub fn set_partitions(&self, partitions: &[Partition]) -> Result<GptLayout> {
        let entries: Vec<_> = partitions
            .iter()
            .map(Partition::entry)
            .collect::<Result<_>>()?;
        let bytes = offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry)
            + size_of_val(entries.as_slice());
        // The disk ID and the usable range stay as they are.
        let mut buffer = self.layout_buffer()?;
        if buffer.len() * 8 < bytes {
            buffer.resize(bytes.div_ceil(8), 0);
        }
        let layout = buffer.as_mut_ptr().cast::<DRIVE_LAYOUT_INFORMATION_EX>();
        // SAFETY: the buffer holds a layout, and has room for the entries after
        // its header.
        unsafe {
            if (*layout).PartitionStyle != PARTITION_STYLE_GPT as u32 {
                return Err(not_gpt());
            }
            (*layout).PartitionCount = entries.len() as u32;
            (&raw mut (*layout).PartitionEntry)
                .cast::<PARTITION_INFORMATION_EX>()
                .copy_from_nonoverlapping(entries.as_ptr(), entries.len());
        }
        // Windows doesn't take less than the structure, which has room for one
        // entry.
        let bytes = bytes.max(size_of::<DRIVE_LAYOUT_INFORMATION_EX>());
        let input = (buffer.as_ptr().cast(), bytes);
        // SAFETY: the buffer holds the layout with its entries.
        unsafe { ioctl::raw(self.raw(), IOCTL_DISK_SET_DRIVE_LAYOUT_EX, input, NONE_OUT) }?;
        self.gpt_layout()
    }

    /// Makes this a GPT disk with a 128 MB Microsoft reserved partition, and
    /// one basic data partition without a drive letter over the rest. Returns
    /// the disk ID and the data partition, which shows up as a volume once the
    /// disk is online.
    ///
    /// This erases the disk's partition table. For other partitions, use
    /// [`initialize_gpt`](Self::initialize_gpt) and
    /// [`set_partitions`](Self::set_partitions).
    pub fn create_data_partition(&self) -> Result<(Guid, Partition)> {
        let layout = self.initialize_gpt(None)?;
        let end = layout.usable_offset + layout.usable_length;
        let offset = FIRST_PARTITION_OFFSET + RESERVED_PARTITION_BYTES;
        if end <= offset {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "the disk is too small",
            ));
        }
        let reserved = Partition::new(
            Partition::MICROSOFT_RESERVED,
            FIRST_PARTITION_OFFSET,
            RESERVED_PARTITION_BYTES,
        )?;
        let data = Partition {
            attributes: GPT_BASIC_DATA_ATTRIBUTE_NO_DRIVE_LETTER,
            ..Partition::new(Partition::BASIC_DATA, offset, end - offset)?
        };
        let id = data.id;
        let layout = self.set_partitions(&[reserved, data])?;
        let data = layout.partitions.into_iter().find(|data| data.id == id);
        let data = data.ok_or_else(|| {
            Error::with_detail(
                codes::ERROR_NOT_FOUND,
                "the new partition isn't in the layout",
            )
        })?;
        Ok((layout.disk_id, data))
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
        // One of these can be where the new volume will be, and can still show
        // up for a moment after its partition is gone.
        let before = self.volumes()?;
        let (disk_id, partition) = self.create_data_partition()?;
        let volume_path = self.wait_for(Duration::from_secs(60), || {
            let volume = self.volume_on(&partition)?;
            Ok(volume.filter(|volume| !before.contains(volume)))
        })?;
        format_volume(&volume_path, options)?;
        Ok(FormattedVolume {
            volume_path,
            disk_id,
            partition_id: partition.id,
        })
    }

    /// Grows the last basic data partition over any free space right after it,
    /// and its NTFS file system with it. Returns `false` if there was nothing
    /// to grow.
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
        else {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "the disk has no data partition",
            ));
        };
        let end = partition.offset + partition.length;
        // The free space ends at the next partition or at the end of the disk.
        let free_end = layout
            .partitions
            .iter()
            .map(|p| p.offset)
            .filter(|&offset| offset >= end)
            .min()
            .unwrap_or(layout.usable_offset + layout.usable_length);
        let mut length = partition.length;
        if end < free_end {
            let grow = DISK_GROW_PARTITION {
                PartitionNumber: partition.number,
                BytesToGrow: (free_end - end) as i64,
            };
            // SAFETY: the IOCTL takes a DISK_GROW_PARTITION.
            unsafe { ioctl::send(self.raw(), IOCTL_DISK_GROW_PARTITION, &grow) }?;
            // SAFETY: the IOCTL takes no buffers.
            unsafe { ioctl::raw(self.raw(), IOCTL_DISK_UPDATE_PROPERTIES, NONE_IN, NONE_OUT) }?;
            length += free_end - end;
        }
        let volume_path = self.wait_for_volume_on(partition, Duration::from_secs(60))?;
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
    pub(crate) handle: OwnedHandle,
}

/// A part of a disk that belongs to a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VolumeExtent {
    /// The number of the disk, as in `\\.\PhysicalDrive<number>`.
    pub disk_number: u32,
    /// Where the part starts on the disk, in bytes.
    pub offset: u64,
    /// The part's size in bytes.
    pub length: u64,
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
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            handle: open_device(path.as_ref(), READ_WRITE, FILE_ATTRIBUTE_NORMAL)?,
        })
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

    /// Where on which disks the volume is
    /// (`IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`). A volume on one partition has
    /// one extent, the partition's.
    pub fn extents(&self) -> Result<Vec<VolumeExtent>> {
        extents(self.raw())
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

/// Where a volume is. It takes any handle to one, whatever it was opened for.
fn extents(volume: HANDLE) -> Result<Vec<VolumeExtent>> {
    let mut count = 1;
    loop {
        let bytes =
            offset_of!(VOLUME_DISK_EXTENTS, Extents) + count as usize * size_of::<DISK_EXTENT>();
        let mut buffer = aligned_buffer(bytes);
        let output = (buffer.as_mut_ptr().cast(), buffer.len() * 8);
        // SAFETY: the buffer is aligned and writable for its length.
        let result = unsafe {
            ioctl::raw(
                volume,
                IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                NONE_IN,
                output,
            )
        };
        let data = buffer.as_ptr().cast::<VOLUME_DISK_EXTENTS>();
        // SAFETY: the buffer is large enough for the count, which is also there
        // when the extents don't fit.
        let found = unsafe { (*data).NumberOfDiskExtents };
        match result {
            Err(error) if error.code() == codes::ERROR_MORE_DATA && found > count => count = found,
            Err(error) => return Err(error),
            Ok(_) => {
                // SAFETY: the buffer holds this many extents after the count.
                let extents = unsafe {
                    let first = (&raw const (*data).Extents).cast::<DISK_EXTENT>();
                    core::slice::from_raw_parts(first, found as usize)
                };
                return Ok(extents
                    .iter()
                    .map(|extent| VolumeExtent {
                        disk_number: extent.DiskNumber,
                        offset: extent.StartingOffset as u64,
                        length: extent.ExtentLength as u64,
                    })
                    .collect());
            }
        }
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
        Disk::open(self.physical_path()?)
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

/// The virtual disk file behind the volume that holds `path`, which can be a
/// file, a folder or a volume such as `\\?\Volume{..}`. Returns `None` if the
/// volume isn't on a virtual disk.
///
/// If that file is on another virtual disk itself, ask again with its path to
/// find that one.
pub fn backing_virtual_disk(path: impl AsRef<Path>) -> Result<Option<PathBuf>> {
    let handle = open_file(path.as_ref())?;
    let dependencies = match storage_dependencies(handle.as_handle(), DependencyQuery::HOST_VOLUMES)
    {
        Ok(dependencies) => dependencies,
        Err(error) if error.code() == codes::ERROR_VIRTDISK_NOT_VIRTUAL_DISK => return Ok(None),
        Err(error) => return Err(error),
    };
    // The rest are the parents of a differencing disk.
    let attached = dependencies
        .iter()
        .find(|dependency| !dependency.flags.contains(DependencyFlags::PARENT));
    Ok(attached.map(|dependency| {
        let mut file = PathBuf::from(&dependency.host_volume_name);
        file.push(
            dependency
                .dependent_volume_relative_path
                .trim_start_matches('\\'),
        );
        file
    }))
}
