// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Disks and volumes: the devices an attached virtual disk shows up as.

use core::mem::offset_of;
use std::ffi::OsString;
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_DEVICE_DISK, FILE_FLAG_NO_BUFFERING, FindFirstVolumeW,
    FindNextVolumeW, FindVolumeClose, GetVolumeInformationByHandleW,
    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, IOCTL_VOLUME_IS_OFFLINE, IOCTL_VOLUME_OFFLINE,
    IOCTL_VOLUME_ONLINE, PARTITION_BASIC_DATA_GUID, PARTITION_MSFT_RECOVERY_GUID,
    PARTITION_MSFT_RESERVED_GUID, PARTITION_SYSTEM_GUID,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_DISK, CREATE_DISK_0, CREATE_DISK_GPT, DISK_EXTENT, DISK_GROW_PARTITION,
    DRIVE_LAYOUT_INFORMATION_EX, FILE_FS_PERSISTENT_VOLUME_INFORMATION, FSCTL_DISMOUNT_VOLUME,
    FSCTL_EXTEND_VOLUME, FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_SET_PERSISTENT_VOLUME_STATE,
    GET_DISK_ATTRIBUTES, GET_LENGTH_INFORMATION, IOCTL_DISK_CREATE_DISK,
    IOCTL_DISK_GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_GET_LENGTH_INFO,
    IOCTL_DISK_GROW_PARTITION, IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_DISK_SET_DRIVE_LAYOUT_EX,
    IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_GET_DEVICE_NUMBER, NTFS_VOLUME_DATA_BUFFER,
    PARTITION_INFORMATION_EX, PARTITION_INFORMATION_EX_0, PARTITION_INFORMATION_GPT,
    PARTITION_STYLE_GPT, PERSISTENT_VOLUME_STATE_SHORT_NAME_CREATION_DISABLED, SET_DISK_ATTRIBUTES,
    STORAGE_DEVICE_NUMBER, VOLUME_DISK_EXTENTS,
};
use winerror_rs::{Error, HResult, Result, codes};
use winutils_rs::guid::Guid;
use winutils_rs::security::{SecurityDescriptor, with_privileges};
use winutils_rs::wide;

use crate::disk::{AttachOptions, VirtualDisk};
use crate::flags::{
    AttachFlags, DependencyFlags, DependencyQuery, DiskAttributes, PartitionAttributes,
};
use crate::format::{FormatOptions, format_volume};
use crate::info::storage_dependencies;
use crate::ioctl::{self, NONE_IN, NONE_OUT, READ, READ_WRITE, open_device, open_file};
use crate::notify::{DeviceNotification, VOLUME_INTERFACE};
use crate::sys::{aligned_buffer, from_guid, guid};

/// The size of the Microsoft reserved partition [`Disk::format`] creates.
const RESERVED_PARTITION_BYTES: u64 = 128 << 20;
/// Where [`Disk::format`] starts the first partition.
const FIRST_PARTITION_OFFSET: u64 = 1 << 20;
/// How long the volumes of a disk get to show up.
const VOLUME_TIMEOUT: Duration = Duration::from_secs(60);
/// Asks a volume for the name of its device. It's in `mountmgr.h`, and not in
/// windows-sys.
const IOCTL_MOUNTDEV_QUERY_DEVICE_NAME: u32 = 0x004D_0008;

/// An open disk device, such as `\\.\PhysicalDrive2`, or the CD drive of an
/// attached ISO image, such as `\\.\CDROM1`. The handle closes on drop.
///
/// Get one for an attached virtual disk with
/// [`VirtualDisk::disk`](crate::VirtualDisk::disk).
///
/// ```no_run
/// # fn main() -> virtdisk_rs::Result<()> {
/// use virtdisk_rs::{AttachFlags, VirtualDisk};
///
/// let vhd = VirtualDisk::create("data.vhdx").size(4 << 30).create()?;
/// vhd.attach().flags(AttachFlags::NO_DRIVE_LETTER).attach()?;
/// let disk = vhd.disk()?;
/// let formatted = disk.format("NTFS")?;
/// std::fs::write(formatted.volume_path.join("hello.txt"), "hello")?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Disk {
    pub(crate) handle: OwnedHandle,
}

/// A volume [`Disk::format`] created.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct FormattedVolume {
    /// The path of the volume, as [`Disk::volumes`] has it.
    pub volume_path: PathBuf,
    /// The GPT disk ID.
    pub disk_id: Guid,
    /// The GPT ID of the data partition.
    pub partition_id: Guid,
}

/// A partition of a GPT disk. [`Partition::new`] makes one for
/// [`Disk::set_partitions`], and its fields can be changed after that.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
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
    /// The GPT attributes.
    pub attributes: PartitionAttributes,
    /// The partition's name: up to 36 UTF-16 units, and often empty.
    pub name: String,
}

impl Partition {
    /// A basic data partition (`PARTITION_BASIC_DATA_GUID`).
    pub const BASIC_DATA: Guid = from_guid(PARTITION_BASIC_DATA_GUID);
    /// The Microsoft reserved partition (`PARTITION_MSFT_RESERVED_GUID`).
    pub const MICROSOFT_RESERVED: Guid = from_guid(PARTITION_MSFT_RESERVED_GUID);
    /// The partition that UEFI firmware boots from (`PARTITION_SYSTEM_GUID`).
    pub const EFI_SYSTEM: Guid = from_guid(PARTITION_SYSTEM_GUID);
    /// A recovery partition of Windows (`PARTITION_MSFT_RECOVERY_GUID`).
    pub const MICROSOFT_RECOVERY: Guid = from_guid(PARTITION_MSFT_RECOVERY_GUID);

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
            attributes: PartitionAttributes::empty(),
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
            attributes: PartitionAttributes::from_bits_retain(gpt.Attributes),
            name: wide::from_wide_lossy(&gpt.Name),
        })
    }

    fn entry(&self) -> Result<PARTITION_INFORMATION_EX> {
        let mut gpt = PARTITION_INFORMATION_GPT {
            PartitionType: guid(self.partition_type),
            PartitionId: guid(self.id),
            Attributes: self.attributes.bits(),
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
#[non_exhaustive]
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

impl GptLayout {
    /// The partition with the ID of `partition`, as it is in this layout.
    fn find(&self, partition: &Partition) -> Result<&Partition> {
        let found = self.partitions.iter().find(|p| p.id == partition.id);
        found.ok_or_else(|| {
            Error::with_detail(
                codes::ERROR_NOT_FOUND,
                format!("the disk has no partition {}", partition.id),
            )
        })
    }

    /// How many bytes right behind `partition` belong to no other one.
    fn free_behind(&self, partition: &Partition) -> u64 {
        let end = partition.offset + partition.length;
        let next = self.partitions.iter().map(|p| p.offset);
        let next = next.filter(|&offset| offset >= end).min();
        let free_end = next.unwrap_or(self.usable_offset + self.usable_length);
        free_end.saturating_sub(end)
    }
}

impl Disk {
    /// Opens a disk by path: a device path such as `\\.\PhysicalDrive2` or
    /// `\\?\scsi#disk&..`, for reading and writing. Needs administrator rights.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path.as_ref(), READ_WRITE)
    }

    /// Opens a disk as [`open`](Self::open) does, but only for reading.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path.as_ref(), READ)
    }

    fn open_with(path: &Path, access: u32) -> Result<Self> {
        let flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING;
        let handle = open_device(path, access, flags)?;
        Ok(Self { handle })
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

    /// The disk number, as in `\\.\PhysicalDrive<number>`. It fails for an ISO
    /// image, which is a CD drive.
    pub fn number(&self) -> Result<u32> {
        let (kind, number) = device_number(self.raw())?;
        if kind != FILE_DEVICE_DISK {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "the device isn't a hard disk",
            ));
        }
        Ok(number)
    }

    /// Whether the disk is offline or read-only.
    pub fn attributes(&self) -> Result<DiskAttributes> {
        // SAFETY: the IOCTL returns a GET_DISK_ATTRIBUTES.
        let info: GET_DISK_ATTRIBUTES =
            unsafe { ioctl::query(self.raw(), IOCTL_DISK_GET_DISK_ATTRIBUTES) }?;
        Ok(DiskAttributes::from_bits_retain(info.Attributes))
    }

    /// Takes the disk offline or makes it read-only, or both or neither, until
    /// it's attached again or the host restarts.
    ///
    /// Programs lose their access to the volumes of a disk that goes offline.
    pub fn set_attributes(&self, attributes: DiskAttributes) -> Result<()> {
        let attributes = SET_DISK_ATTRIBUTES {
            Version: size_of::<SET_DISK_ATTRIBUTES>() as u32,
            Persist: 0,
            Reserved1: [0; 3],
            Attributes: attributes.bits(),
            AttributesMask: DiskAttributes::all().bits(),
            Reserved2: [0; 4],
        };
        // SAFETY: the IOCTL takes a SET_DISK_ATTRIBUTES.
        unsafe { ioctl::send(self.raw(), IOCTL_DISK_SET_DISK_ATTRIBUTES, &attributes) }
    }

    /// Brings the disk online and makes it writable, so that its volumes show
    /// up. The same as [`set_attributes`](Self::set_attributes) with none.
    ///
    /// Windows leaves a new disk offline if the host's policy for new disks says
    /// so (`san` in `diskpart`). Several copies of one disk can be online at the
    /// same time: they keep its IDs, and the volumes of the later ones get other
    /// paths.
    pub fn set_online(&self) -> Result<()> {
        self.set_attributes(DiskAttributes::empty())
    }

    /// The paths of the volumes on this disk, also of those that go over several
    /// disks.
    ///
    /// Each is the volume's root folder, `\\?\Volume{..}\`. Without the last
    /// backslash, it would be the volume's device, which has no files. The
    /// functions here that take a volume, such as [`Volume::open`], accept both.
    pub fn volumes(&self) -> Result<Vec<PathBuf>> {
        self.volumes_at(None)
    }

    /// The path of the volume on `partition`, or `None` if it doesn't show up as
    /// one.
    pub fn volume_on(&self, partition: &Partition) -> Result<Option<PathBuf>> {
        let volumes = self.volumes_at(Some(partition.offset))?;
        Ok(volumes.into_iter().next())
    }

    /// The volumes on this disk, or only the one on the partition at `offset`.
    fn volumes_at(&self, offset: Option<u64>) -> Result<Vec<PathBuf>> {
        let device = device_number(self.raw())?;
        let is_here = |volume: HANDLE| match device {
            (FILE_DEVICE_DISK, number) => extents(volume).is_ok_and(|extents| {
                extents.iter().any(|extent| {
                    extent.disk_number == number && offset.is_none_or(|at| extent.offset == at)
                })
            }),
            // The volume in a CD drive is the drive, and on no disk.
            _ => offset.is_none() && device_number(volume).is_ok_and(|number| number == device),
        };
        let mut volumes = all_volumes()?;
        volumes.retain(|volume| {
            // The ones that can't be opened aren't on this disk.
            open_device(volume, 0, FILE_ATTRIBUTE_NORMAL)
                .is_ok_and(|volume| is_here(volume.as_raw_handle()))
        });
        Ok(volumes)
    }

    /// Waits up to `timeout` for a volume on this disk to show up and
    /// returns its path. If the disk has several, it's any of them:
    /// [`wait_for_volume_on`](Self::wait_for_volume_on) waits for the one on a
    /// given partition.
    ///
    /// This only waits. The volumes of a disk that is offline never show up, and
    /// Windows can lose those of one that is online:
    /// [`bring_volume_online`](Self::bring_volume_online) sees to that too.
    pub fn wait_for_volume(&self, timeout: Duration) -> Result<PathBuf> {
        self.wait_for(timeout, false, || Ok(self.volumes()?.into_iter().next()))
    }

    /// Like [`wait_for_volume`](Self::wait_for_volume), for the volume on
    /// `partition`.
    pub fn wait_for_volume_on(&self, partition: &Partition, timeout: Duration) -> Result<PathBuf> {
        self.wait_for(timeout, false, || self.volume_on(partition))
    }

    /// Brings the disk and its volume online, waits up to `timeout` until the
    /// volume is there, and returns its path. If the disk has several, it's any
    /// of them.
    ///
    /// Windows Server 2022 loses the volumes of some disks, if others with the
    /// same ID come or go at the same time, such as the children of one parent. So
    /// if none shows up for 2 seconds, this takes the disk offline and online
    /// again, which brings them back. If it doesn't, this tries again after 4 more
    /// seconds, after 8, and so on.
    ///
    /// To do it step by step, call [`set_online`](Self::set_online), then
    /// [`wait_for_volume_on`](Self::wait_for_volume_on), and then
    /// [`Volume::set_online`].
    pub fn bring_volume_online(&self, timeout: Duration) -> Result<PathBuf> {
        let volume = self.wait_for(timeout, true, || Ok(self.volumes()?.into_iter().next()))?;
        Volume::open(&volume)?.set_online()?;
        Ok(volume)
    }

    /// Waits for what `find` looks for. If `online`, this keeps the disk online
    /// meanwhile, and brings back volumes that Windows lost.
    fn wait_for(
        &self,
        timeout: Duration,
        online: bool,
        find: impl Fn() -> Result<Option<PathBuf>>,
    ) -> Result<PathBuf> {
        // Most volumes take a tenth of this.
        const PATIENCE: Duration = Duration::from_secs(2);
        let (sender, arrivals) = mpsc::channel();
        let _registration =
            DeviceNotification::device_interfaces(VOLUME_INTERFACE, move |event| {
                if event.arrived {
                    let _ = sender.send(());
                }
            })?;
        let start = Instant::now();
        let (mut online_since, mut patience) = (start, PATIENCE);
        loop {
            let volume = find()?;
            // After that: the volumes of a disk that goes offline are still
            // there for a moment. A CD drive has no attributes.
            let attributes = self.attributes().unwrap_or_default();
            let offline = attributes.contains(DiskAttributes::OFFLINE);
            if let (Some(volume), false) = (volume, offline) {
                return Ok(volume);
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                let detail = match offline {
                    true => "no volume showed up on the disk, which is offline",
                    false => "no volume showed up on the disk",
                };
                return Err(Error::with_detail(codes::ERROR_TIMEOUT, detail));
            }
            if online && offline {
                // Again each time: Windows can still be deciding about a disk that
                // was just attached, and take it offline after this.
                self.set_online()?;
                online_since = Instant::now();
            } else if online && online_since.elapsed() >= patience {
                // The partitions are there, but not their volumes. Waiting longer
                // doesn't help then, nor does another `set_online` alone. It does if
                // the computer is only slow, so the next try comes later.
                let hidden = attributes | DiskAttributes::OFFLINE;
                if self.set_attributes(hidden).is_ok() {
                    self.set_attributes(attributes)?;
                }
                online_since = Instant::now();
                patience *= 2;
            }
            // Nothing tells when Windows takes the disk offline, so look each second.
            let _ = arrivals.recv_timeout(left.min(Duration::from_secs(1)));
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
    /// one, and returns its layout. Brings the disk online for that.
    ///
    /// This erases the disk's partition table.
    pub fn initialize_gpt(&self, disk_id: Option<Guid>) -> Result<GptLayout> {
        self.set_online()?;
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

    /// Makes this a GPT disk with a 128 MiB Microsoft reserved partition, and
    /// one basic data partition without a drive letter over the rest. Returns
    /// the disk ID and the data partition, which shows up as a volume soon after.
    ///
    /// This erases the disk's partition table. The disk must be larger than 130
    /// MiB. For a smaller one or other partitions, use
    /// [`initialize_gpt`](Self::initialize_gpt) and
    /// [`set_partitions`](Self::set_partitions).
    pub fn create_data_partition(&self) -> Result<(Guid, Partition)> {
        let offset = FIRST_PARTITION_OFFSET + RESERVED_PARTITION_BYTES;
        // The last MiB has the second copy of the partition table. Look before
        // anything is erased.
        if self.length()? <= offset + (1 << 20) {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "the disk is too small: it must be larger than 130 MiB",
            ));
        }
        let layout = self.initialize_gpt(None)?;
        let end = layout.usable_offset + layout.usable_length;
        let reserved = Partition::new(
            Partition::MICROSOFT_RESERVED,
            FIRST_PARTITION_OFFSET,
            RESERVED_PARTITION_BYTES,
        )?;
        let mut data = Partition::new(Partition::BASIC_DATA, offset, end - offset)?;
        data.attributes = PartitionAttributes::NO_DRIVE_LETTER;
        let layout = self.set_partitions(&[reserved, data.clone()])?;
        Ok((layout.disk_id, layout.find(&data)?.clone()))
    }

    /// Partitions the disk with [`create_data_partition`](Self::create_data_partition),
    /// waits up to a minute for the volume and formats it with
    /// `file_system` (such as `"NTFS"`).
    ///
    /// This erases the disk. Needs administrator rights.
    pub fn format(&self, file_system: &str) -> Result<FormattedVolume> {
        self.format_with(&FormatOptions::new(file_system))
    }

    /// [`format`](Self::format) with more options. The format is always
    /// [forced](FormatOptions::force): other programs look at a new volume as
    /// soon as it's there.
    pub fn format_with(&self, options: &FormatOptions) -> Result<FormattedVolume> {
        // One of these can be where the new volume will be, and can still show
        // up for a moment after its partition is gone.
        let before = self.volumes()?;
        let (disk_id, partition) = self.create_data_partition()?;
        let volume_path = self.wait_for(VOLUME_TIMEOUT, true, || {
            let volume = self.volume_on(&partition)?;
            Ok(volume.filter(|volume| !before.contains(volume)))
        })?;
        format_volume(&volume_path, &options.clone().force(true))?;
        Ok(FormattedVolume {
            volume_path,
            disk_id,
            partition_id: partition.id,
        })
    }

    /// Makes `partition` `bytes` longer, into the free space right behind it.
    /// Its file system stays as it is, until [`Volume::extend`] grows it.
    pub fn grow_partition(&self, partition: &Partition, bytes: u64) -> Result<()> {
        let too_long = |_| Error::with_detail(codes::E_INVALIDARG, "the partition is too long");
        let grow = DISK_GROW_PARTITION {
            PartitionNumber: self.gpt_layout()?.find(partition)?.number,
            BytesToGrow: bytes.try_into().map_err(too_long)?,
        };
        // SAFETY: the IOCTL takes a DISK_GROW_PARTITION.
        unsafe { ioctl::send(self.raw(), IOCTL_DISK_GROW_PARTITION, &grow) }?;
        self.update_properties()
    }

    /// Makes Windows look at the size of the disk and its partitions again.
    fn update_properties(&self) -> Result<()> {
        // SAFETY: the IOCTL takes no buffers.
        unsafe { ioctl::raw(self.raw(), IOCTL_DISK_UPDATE_PROPERTIES, NONE_IN, NONE_OUT) }?;
        Ok(())
    }

    /// Grows the last basic data partition of a GPT disk over any free space
    /// right after it, and its NTFS file system with it. Returns `false` if
    /// there was nothing to grow.
    ///
    /// Call it after growing the virtual disk, for example with
    /// [`VirtualDisk::resize`](crate::VirtualDisk::resize). The disk has to be
    /// online.
    pub fn expand_volume(&self) -> Result<bool> {
        self.update_properties()?;
        let partitions = self.gpt_layout()?.partitions.into_iter();
        let last = partitions
            .filter(|partition| partition.partition_type == Partition::BASIC_DATA)
            .max_by_key(|partition| partition.offset);
        let none = || Error::with_detail(codes::E_INVALIDARG, "the disk has no data partition");
        self.expand_volume_on(&last.ok_or_else(none)?)
    }

    /// Like [`expand_volume`](Self::expand_volume), for `partition` and the
    /// volume on it.
    ///
    /// Nothing changes if the volume doesn't have NTFS. For other file systems,
    /// [`grow_partition`](Self::grow_partition) makes the room.
    pub fn expand_volume_on(&self, partition: &Partition) -> Result<bool> {
        self.update_properties()?;
        let layout = self.gpt_layout()?;
        let partition = layout.find(partition)?;
        let volume = self.wait_for_volume_on(partition, VOLUME_TIMEOUT)?;
        // With a handle of its own, so that the next one gets the file system.
        Volume::open(&volume)?.set_online()?;
        let volume = Volume::open(&volume)?;
        let ntfs = volume.ntfs_info()?;
        let free = layout.free_behind(partition);
        if free > 0 {
            self.grow_partition(partition, free)?;
        }
        let sectors = (partition.length + free) / u64::from(ntfs.bytes_per_sector);
        if sectors <= ntfs.most_sectors() {
            return Ok(false);
        }
        volume.extend(sectors)?;
        Ok(true)
    }
}

/// The kind of a device and its number, which only devices of the same kind
/// don't share: the first disk and the first CD drive are both 0.
fn device_number(device: HANDLE) -> Result<(u32, u32)> {
    // SAFETY: the IOCTL returns a STORAGE_DEVICE_NUMBER.
    let number: STORAGE_DEVICE_NUMBER =
        unsafe { ioctl::query(device, IOCTL_STORAGE_GET_DEVICE_NUMBER) }?;
    Ok((number.DeviceType, number.DeviceNumber))
}

/// An open volume, such as `\\?\Volume{..}` or `\\.\C:`. The handle closes
/// on drop.
#[derive(Debug)]
pub struct Volume {
    pub(crate) handle: OwnedHandle,
}

/// A part of a disk that belongs to a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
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
#[non_exhaustive]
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

impl NtfsInfo {
    /// The most sectors that the partition can have without room for another
    /// cluster. NTFS keeps the last sector for a copy of the first one, and
    /// doesn't count it.
    fn most_sectors(&self) -> u64 {
        self.total_sectors + u64::from(self.bytes_per_cluster / self.bytes_per_sector)
    }
}

impl Volume {
    /// Opens a volume for reading and writing. A trailing backslash is
    /// ignored. Needs administrator rights.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let handle = open_device(path.as_ref(), READ_WRITE, FILE_ATTRIBUTE_NORMAL)?;
        Ok(Self { handle })
    }

    /// Opens a volume as [`open`](Self::open) does, but only for reading.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let handle = open_device(path.as_ref(), READ, FILE_ATTRIBUTE_NORMAL)?;
        Ok(Self { handle })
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

    /// Has NTFS give new files a short name (8.3) as well, from now on.
    pub(crate) fn turn_on_short_names(&self) -> Result<()> {
        let state = FILE_FS_PERSISTENT_VOLUME_INFORMATION {
            VolumeFlags: 0,
            FlagMask: PERSISTENT_VOLUME_STATE_SHORT_NAME_CREATION_DISABLED,
            Version: 1,
            Reserved: 0,
        };
        // SAFETY: the FSCTL takes this structure.
        unsafe { ioctl::send(self.raw(), FSCTL_SET_PERSISTENT_VOLUME_STATE, &state) }
    }

    /// Whether the volume is online. Windows brings new volumes online by
    /// itself, unless automount is off (`mountvol /N`).
    pub fn is_online(&self) -> Result<bool> {
        match self.control(IOCTL_VOLUME_IS_OFFLINE) {
            Ok(()) => Ok(false),
            // The way in which it says no.
            Err(error) if error.code() == codes::ERROR_GEN_FAILURE => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Brings the volume online, so that the files on it can be used.
    ///
    /// A handle from before, such as this `Volume`, stays without the file
    /// system. So open the volume again for [`ntfs_info`](Self::ntfs_info) or
    /// [`extend`](Self::extend):
    ///
    /// ```no_run
    /// # fn example(path: &str) -> virtdisk_rs::Result<()> {
    /// use virtdisk_rs::Volume;
    ///
    /// Volume::open(path)?.set_online()?;
    /// println!("{:?}", Volume::open(path)?.ntfs_info()?);
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_online(&self) -> Result<()> {
        let was_online = self.is_online()?;
        self.control(IOCTL_VOLUME_ONLINE)?;
        if !was_online {
            // The volume is online, whatever comes of this.
            let _ = self.look_for_file_system();
        }
        Ok(())
    }

    /// Makes Windows look for the file system of a volume that just came online.
    ///
    /// Whoever opens a volume that is offline gets it without its file system, and
    /// then so does everybody until the last of these handles is closed, also once
    /// the volume is online. Other programs have some too, such as those that look at
    /// each new volume. A dismount ends this at once, but only through a handle from
    /// after the volume came online: through an older one it makes things worse, as
    /// nobody can open the volume any more until that handle is closed.
    fn look_for_file_system(&self) -> Result<()> {
        let volume = Self::open(self.device_path()?)?;
        if volume.is_raw() {
            volume.control(FSCTL_DISMOUNT_VOLUME)?;
        }
        Ok(())
    }

    /// A path that opens the volume again.
    fn device_path(&self) -> Result<PathBuf> {
        // A MOUNTDEV_NAME: the name's length in bytes, then the name.
        let mut buffer = [0u16; 256];
        let output = (buffer.as_mut_ptr().cast(), size_of_val(&buffer));
        // SAFETY: the buffer is writable for its length, and everything in a
        // MOUNTDEV_NAME has 16 bits.
        unsafe {
            ioctl::raw(
                self.raw(),
                IOCTL_MOUNTDEV_QUERY_DEVICE_NAME,
                NONE_IN,
                output,
            )
        }?;
        let [length, name @ ..] = &buffer;
        let name = &name[..name.len().min(usize::from(*length) / 2)];
        let mut path = OsString::from(r"\\?\GLOBALROOT");
        path.push(wide::os_from_wide(name));
        Ok(path.into())
    }

    /// Whether this is a volume without a file system, or from before it had one.
    fn is_raw(&self) -> bool {
        let mut name = [0; 16];
        // SAFETY: the handle is open, the name's buffer as long as said, and
        // nothing else is asked for.
        let known = unsafe {
            GetVolumeInformationByHandleW(
                self.raw(),
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        known != 0 && wide::from_wide_lossy(&name) == "RAW"
    }

    /// Takes the volume offline, until [`set_online`](Self::set_online): Windows
    /// doesn't mount its file system then. One that is mounted already stays, and
    /// its files can still be used.
    pub fn set_offline(&self) -> Result<()> {
        self.control(IOCTL_VOLUME_OFFLINE)
    }

    /// Sends a control code that takes and returns nothing.
    fn control(&self, code: u32) -> Result<()> {
        // SAFETY: the IOCTL takes no buffers.
        unsafe { ioctl::raw(self.raw(), code, NONE_IN, NONE_OUT) }.map(drop)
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

/// The paths of every volume in the system, as [`Disk::volumes`] has them.
pub fn all_volumes() -> Result<Vec<PathBuf>> {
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
        volumes.push(wide::os_from_wide(&name).into());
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

/// How the host caches writes to an attached virtual disk, for
/// [`AttachOptions::cache_mode`] and [`VirtualDisk::set_cache_mode`].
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

impl AttachOptions<'_> {
    /// Attaches the disk with a cache mode.
    pub(crate) fn attach_with(&self, cache_mode: CacheMode) -> Result<()> {
        let mut flags = self.flags;
        let range = self.range.clone().unwrap_or_default();
        if self.range.is_some() {
            flags |= AttachFlags::RESTRICTED_RANGE;
        }
        let security = self.security.map_or(&[][..], SecurityDescriptor::as_bytes);
        let request = SurfaceRequest {
            request_level: 1,
            flags: flags.bits(),
            provider_flags: 0,
            security_descriptor_offset: match security {
                [] => 0,
                _ => size_of::<SurfaceRequest>() as u32,
            },
            security_descriptor_length: security.len() as u32,
            internal_reserved_flags: 0,
            cache_mode: cache_mode.0,
            qos_flow_id: guid(Guid::NIL),
            restricted_offset: range.start,
            restricted_length: range.end - range.start,
        };
        let length = size_of::<SurfaceRequest>() + security.len();
        let mut buffer = aligned_buffer(length);
        let start = buffer.as_mut_ptr().cast::<SurfaceRequest>();
        // SAFETY: the buffer is aligned, and has room for the request and the
        // security descriptor behind it.
        unsafe {
            start.write(request);
            let after = start.add(1).cast::<u8>();
            after.copy_from_nonoverlapping(security.as_ptr(), security.len());
        }
        let input = (buffer.as_ptr().cast(), length);
        with_privileges(&["SeManageVolumePrivilege"], || {
            let code = IOCTL_STORAGE_SURFACE_VIRTUAL_DISK;
            // SAFETY: the IOCTL takes this request.
            unsafe { ioctl::raw(self.disk.raw(), code, input, NONE_OUT) }.map(drop)
        })
    }
}

impl VirtualDisk {
    /// Opens the disk device of this attached virtual disk, or the CD drive of
    /// an ISO image, for reading and writing. [`Disk::open_read_only`] opens the
    /// one at [`physical_path`](Self::physical_path) without write access. Both
    /// need administrator rights.
    pub fn disk(&self) -> Result<Disk> {
        Disk::open(self.physical_path()?)
    }

    /// Changes the cache mode of the attached disk. Needs administrator rights.
    ///
    /// This uses `IOCTL_STORAGE_SET_SURFACE_CACHE_POLICY`, which Windows
    /// doesn't document.
    pub fn set_cache_mode(&self, cache_mode: CacheMode) -> Result<()> {
        let request = CachePolicyRequest {
            request_level: 1,
            cache_mode: cache_mode.0,
        };
        // SAFETY: the IOCTL takes this request.
        unsafe { ioctl::send(self.raw(), IOCTL_STORAGE_SET_SURFACE_CACHE_POLICY, &request) }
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
    // Without a volume, this is a file's whole path on a share.
    Ok(attached.map(|dependency| {
        let file = &dependency.dependent_volume_relative_path;
        dependency.host_volume_name.join(file)
    }))
}
