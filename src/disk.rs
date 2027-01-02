// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Opening, creating and operating on virtual disks.

use std::ops::Range;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{HANDLE, WIN32_ERROR};
use windows_sys::Win32::Storage::Vhd as sys;
use windows_sys::Win32::System::IO::OVERLAPPED;
use winerror_rs::{Error, Result, codes};
use winutils_rs::guid::Guid;
use winutils_rs::security::SecurityDescriptor;
use winutils_rs::wide;

use crate::device::CacheMode;
use crate::flags::{
    AccessMask, AttachFlags, CompactFlags, CreateFlags, ExpandFlags, ForkFlags, MirrorFlags,
    OpenFlags, ResizeFlags,
};
use crate::operation::Operation;
use crate::sys::{check, guid, opt_ptr, split_wide, storage_type, too_small, wide_path};
use crate::types::{DiskFormat, StorageType, VENDOR_MICROSOFT};

/// An open virtual disk: a VHD, VHDX, VHD set or ISO file. The handle closes
/// on drop.
///
/// # Ownership
///
/// A disk attached without [`AttachFlags::PERMANENT_LIFETIME`] detaches when
/// its last handle closes, so dropping the `VirtualDisk` detaches it, unless an
/// [`Operation`] on it still runs. To keep it attached, attach it with that
/// flag, and to detach it later, [`open`](Self::open) it again and call
/// [`detach`](Self::detach). Or give up the handle with
/// [`IntoRawHandle::into_raw_handle`](std::os::windows::io::IntoRawHandle)
/// and close it later. [`FromRawHandle`](std::os::windows::io::FromRawHandle)
/// and [`from_handle`](Self::from_handle) take over a handle, and
/// [`borrow`](Self::borrow) wraps one the caller doesn't own without ever
/// closing it.
///
/// # Paths
///
/// Relative paths are made absolute before Windows gets them. A differencing
/// disk records the absolute path of its parent, and where the parent is from
/// its own folder, so that both can move together.
///
/// ```no_run
/// # fn main() -> virtdisk_rs::Result<()> {
/// use virtdisk_rs::{AttachFlags, VirtualDisk};
///
/// let disk = VirtualDisk::create("scratch.vhdx").size(1 << 30).create()?;
/// disk.attach().flags(AttachFlags::NO_DRIVE_LETTER).attach()?;
/// println!("attached as {}", disk.physical_path()?.display());
/// disk.detach()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct VirtualDisk {
    pub(crate) handle: OwnedHandle,
}

impl VirtualDisk {
    pub(crate) fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// Starts opening an existing virtual disk. Call
    /// [`OpenOptions::open`] to open it.
    pub fn open(path: impl AsRef<Path>) -> OpenOptions {
        OpenOptions::new(path.as_ref())
    }

    /// Starts creating a virtual disk in a new file. Call
    /// [`CreateOptions::create`] to create it.
    pub fn create(path: impl AsRef<Path>) -> CreateOptions {
        CreateOptions::new(path.as_ref())
    }

    /// Starts attaching the disk to the host, so it shows up as a disk device.
    /// Call [`AttachOptions::attach`] to attach it. Attaching needs
    /// administrator rights.
    pub fn attach(&self) -> AttachOptions<'_> {
        AttachOptions {
            disk: self,
            flags: AttachFlags::empty(),
            security: None,
            range: None,
            cache_mode: None,
        }
    }

    /// Detaches the disk from the host. Other programs, and other handles in
    /// this one, lose their access to it and to its volumes.
    ///
    /// Mostly that takes less than a second. But if the disk got new partitions
    /// just before, and the machine is busy, Windows sometimes waits for exactly
    /// three minutes first.
    pub fn detach(&self) -> Result<()> {
        // SAFETY: the handle is valid for the lifetime of self.
        check(unsafe { sys::DetachVirtualDisk(self.raw(), sys::DETACH_VIRTUAL_DISK_FLAG_NONE, 0) })
    }

    /// The path of the disk device an attached disk shows up as, such as
    /// `\\.\PhysicalDrive3`.
    pub fn physical_path(&self) -> Result<PathBuf> {
        let mut buffer = vec![0u16; 260];
        loop {
            let mut bytes = (buffer.len() * 2) as u32;
            // SAFETY: the buffer is writable for `bytes` bytes.
            let code = unsafe {
                sys::GetVirtualDiskPhysicalPath(self.raw(), &mut bytes, buffer.as_mut_ptr())
            };
            if too_small(code) && bytes as usize > buffer.len() * 2 {
                buffer.resize((bytes as usize).div_ceil(2), 0);
                continue;
            }
            check(code)?;
            return Ok(PathBuf::from(wide::os_from_wide(&buffer)));
        }
    }

    /// Adds a parent to a disk opened with [`OpenFlags::CUSTOM_DIFF_CHAIN`] and
    /// [`OpenOptions::read_only`], one level up the chain at a time. Windows
    /// doesn't check that it's the right one.
    pub fn add_parent(&self, parent: impl AsRef<Path>) -> Result<()> {
        let parent = wide_path(parent.as_ref())?;
        // SAFETY: the handle is valid and the path is NUL-terminated.
        check(unsafe { sys::AddVirtualDiskParent(self.raw(), parent.as_ptr()) })
    }

    /// Shrinks the file of a dynamic or differencing disk by giving back
    /// blocks that hold nothing.
    ///
    /// On a disk that is attached read-only, those are the blocks that its
    /// NTFS file system doesn't use. On a detached one, they are the blocks
    /// full of zeros.
    pub fn compact(&self, flags: CompactFlags) -> Result<()> {
        self.compact_async(flags)?.wait()
    }

    /// [`compact`](Self::compact) in the background.
    pub fn compact_async(&self, flags: CompactFlags) -> Result<Operation> {
        let parameters = sys::COMPACT_VIRTUAL_DISK_PARAMETERS {
            Version: sys::COMPACT_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        Operation::start(self, parameters, |disk, parameters, overlapped| {
            // SAFETY: the handle stays open, and the parameters and the
            // OVERLAPPED stay where they are, until the operation has finished.
            unsafe { sys::CompactVirtualDisk(disk, flags.bits() as i32, parameters, overlapped) }
        })
    }

    /// Merges a differencing disk into its parents: copies its blocks into the
    /// file that [`Merge`] says.
    ///
    /// **This changes files that other disks can depend on.** All other
    /// differencing disks over the changed parent become useless. So does this
    /// disk, whose file is left for the caller to delete. None of them may be
    /// attached.
    ///
    /// After a merge that was interrupted, also by dropping its [`Operation`],
    /// this disk still works, and merging it again finishes the work. Until
    /// then, the parent has only a part of its blocks.
    pub fn merge(&self, merge: Merge) -> Result<()> {
        self.merge_async(merge)?.wait()
    }

    /// [`merge`](Self::merge) in the background.
    pub fn merge_async(&self, merge: Merge) -> Result<Operation> {
        let mut parameters = sys::MERGE_VIRTUAL_DISK_PARAMETERS::default();
        match merge {
            Merge::Depth(depth) => {
                parameters.Version = sys::MERGE_VIRTUAL_DISK_VERSION_1;
                parameters.Anonymous.Version1.MergeDepth = depth;
            }
            Merge::Range {
                source_depth,
                target_depth,
            } => {
                parameters.Version = sys::MERGE_VIRTUAL_DISK_VERSION_2;
                parameters.Anonymous.Version2.MergeSourceDepth = source_depth;
                parameters.Anonymous.Version2.MergeTargetDepth = target_depth;
            }
        }
        Operation::start(self, parameters, |disk, parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe {
                sys::MergeVirtualDisk(
                    disk,
                    sys::MERGE_VIRTUAL_DISK_FLAG_NONE,
                    parameters,
                    overlapped,
                )
            }
        })
    }

    /// Grows a detached fixed or dynamic disk to `new_size` bytes. **The
    /// differencing disks over this one become useless.**
    ///
    /// For a VHD file, the disk has to be opened with
    /// [`AccessMask::METAOPS`] in its [`OpenOptions::access`].
    ///
    /// [`resize`](Self::resize) does the same, and can also shrink a disk.
    pub fn expand(&self, new_size: u64, flags: ExpandFlags) -> Result<()> {
        self.expand_async(new_size, flags)?.wait()
    }

    /// [`expand`](Self::expand) in the background.
    pub fn expand_async(&self, new_size: u64, flags: ExpandFlags) -> Result<Operation> {
        let mut parameters = sys::EXPAND_VIRTUAL_DISK_PARAMETERS {
            Version: sys::EXPAND_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.NewSize = new_size;
        Operation::start(self, parameters, |disk, parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe { sys::ExpandVirtualDisk(disk, flags.bits() as i32, parameters, overlapped) }
        })
    }

    /// Grows a disk to `new_size` bytes, or shrinks one in a VHDX file. **The
    /// differencing disks over this one become useless.**
    ///
    /// A size before the end of the last partition is an error, unless `flags`
    /// allow it. The size must be 0 with
    /// [`ResizeFlags::RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE`].
    pub fn resize(&self, new_size: u64, flags: ResizeFlags) -> Result<()> {
        self.resize_async(new_size, flags)?.wait()
    }

    /// [`resize`](Self::resize) in the background.
    pub fn resize_async(&self, new_size: u64, flags: ResizeFlags) -> Result<Operation> {
        let mut parameters = sys::RESIZE_VIRTUAL_DISK_PARAMETERS {
            Version: sys::RESIZE_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.NewSize = new_size;
        Operation::start(self, parameters, |disk, parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe { sys::ResizeVirtualDisk(disk, flags.bits() as i32, parameters, overlapped) }
        })
    }

    /// Starts mirroring the disk into the file `mirror`. The operation goes on
    /// once the copy [is complete](crate::Progress::is_complete), and writes go
    /// to both files, until [`break_mirror`](Self::break_mirror) switches the
    /// disk to the mirror. Cancelling the operation keeps the original file.
    ///
    /// ```no_run
    /// # fn main() -> virtdisk_rs::Result<()> {
    /// use std::time::Duration;
    /// use virtdisk_rs::{MirrorFlags, VirtualDisk};
    ///
    /// let disk = VirtualDisk::open("disk.vhdx").open()?;
    /// let mut mirror = disk.mirror(r"E:\disk.vhdx", MirrorFlags::empty())?;
    /// while !mirror.progress()?.is_complete() {
    ///     // This fails if the mirror did, such as when the volume is full.
    ///     mirror.wait_timeout(Duration::from_millis(100))?;
    /// }
    /// disk.break_mirror()?;
    /// mirror.wait()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn mirror(&self, mirror: impl AsRef<Path>, flags: MirrorFlags) -> Result<Operation> {
        let path = wide_path(mirror.as_ref())?;
        let mut parameters = sys::MIRROR_VIRTUAL_DISK_PARAMETERS {
            Version: sys::MIRROR_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        // The path's buffer moves with `path` into the operation, so the
        // pointer stays valid until the operation finishes.
        parameters.Anonymous.Version1.MirrorVirtualDiskPath = path.as_ptr();
        let parameters = (parameters, path);
        Operation::start(self, parameters, |disk, (parameters, _), overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe { sys::MirrorVirtualDisk(disk, flags.bits() as i32, parameters, overlapped) }
        })
    }

    /// Stops a mirror started with [`mirror`](Self::mirror) and makes the
    /// mirror the disk's file.
    pub fn break_mirror(&self) -> Result<()> {
        // SAFETY: the handle is valid for the lifetime of self.
        check(unsafe { sys::BreakMirrorVirtualDisk(self.raw()) })
    }

    /// Starts copying the disk into the file `path`. The operation goes on once
    /// the copy [is complete](crate::Progress::is_complete), until
    /// [`complete_fork`](Self::complete_fork) switches the disk to the copy. The
    /// original file stays as it was then. [`mirror`](Self::mirror) has an
    /// example of how to wait for the copy.
    ///
    /// It needs a disk opened without [`OpenOptions::access`] and
    /// [`OpenOptions::rw_depth`]. Added in Windows 10 1809 and Windows Server
    /// 2019.
    pub fn fork(&self, path: impl AsRef<Path>, flags: ForkFlags) -> Result<Operation> {
        let path = wide_path(path.as_ref())?;
        let mut parameters = sys::FORK_VIRTUAL_DISK_PARAMETERS {
            Version: sys::FORK_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        // As in `mirror`, the path's buffer lives as long as the operation.
        parameters.Anonymous.Version1.ForkedVirtualDiskPath = path.as_ptr();
        let parameters = (parameters, path);
        Operation::start(self, parameters, |disk, (parameters, _), overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe { sys::ForkVirtualDisk(disk, flags.bits() as i32, parameters, overlapped) }
        })
    }

    /// Completes a fork started with [`fork`](Self::fork): the disk goes on in
    /// the new file. Added in Windows 10 1809 and Windows Server 2019.
    pub fn complete_fork(&self) -> Result<()> {
        // SAFETY: the handle is valid for the lifetime of self.
        check(unsafe { sys::CompleteForkVirtualDisk(self.raw()) })
    }

    /// The parts of `range` that changed since `since`, an ID of the
    /// resilient change tracking (RCT).
    ///
    /// [`set_change_tracking`](Self::set_change_tracking) turns the tracking
    /// on, and [`change_tracking`](Self::change_tracking) has the newest ID. It
    /// stays the newest while the disk changes, also after closing the disk. A
    /// [snapshot](Self::take_snapshot) of a VHD set starts a new one.
    pub fn query_changes(&self, since: &str, range: Range<u64>) -> Result<Vec<Range<u64>>> {
        let since = wide::argument(since)?;
        let mut changes = Vec::new();
        let mut buffer = vec![sys::QUERY_CHANGES_VIRTUAL_DISK_RANGE::default(); 256];
        let mut offset = range.start;
        while offset < range.end {
            let mut count = buffer.len() as u32;
            let mut processed = 0u64;
            // SAFETY: the handle is valid, the ID is NUL-terminated and the
            // range buffer holds `count` entries.
            check(unsafe {
                sys::QueryChangesVirtualDisk(
                    self.raw(),
                    since.as_ptr(),
                    offset,
                    range.end - offset,
                    sys::QUERY_CHANGES_VIRTUAL_DISK_FLAG_NONE,
                    buffer.as_mut_ptr(),
                    &mut count,
                    &mut processed,
                )
            })?;
            changes.extend(
                buffer[..count as usize]
                    .iter()
                    .map(|change| change.ByteOffset..change.ByteOffset + change.ByteLength),
            );
            if processed == 0 {
                // The changes after this would be missing without a word.
                return Err(Error::with_detail(
                    codes::E_UNEXPECTED,
                    format!("Windows stopped looking for changes at byte {offset}"),
                ));
            }
            offset += processed;
        }
        Ok(changes)
    }

    /// Starts building a SCSI command for the disk from the bytes of its command
    /// descriptor block (`cdb`). Call [`RawScsi::send`] to send it.
    pub fn raw_scsi<'a>(&'a self, cdb: &'a [u8]) -> RawScsi<'a> {
        RawScsi {
            disk: self,
            cdb,
            data: ScsiData::None,
            sense: &mut [],
            srb_flags: 0,
            rsvd_handle: false,
        }
    }
}

/// How far a [`VirtualDisk::merge`] reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Merge {
    /// Merge the disk into its parents, `depth` levels up: 1 merges into the
    /// immediate parent. It needs a disk opened with an
    /// [`OpenOptions::rw_depth`] of at least `depth + 1`, and with
    /// [`AccessMask::METAOPS`] in its [`OpenOptions::access`].
    Depth(u32),
    /// Merge the levels from `source_depth` into `target_depth`, counting
    /// the disk itself as 1: `Range { source_depth: 1, target_depth: 2 }`
    /// merges the disk into its parent. It needs a disk opened without
    /// [`OpenOptions::rw_depth`] and [`OpenOptions::access`].
    Range {
        /// The first level to merge from.
        source_depth: u32,
        /// The level to merge into.
        target_depth: u32,
    },
}

/// A SCSI command from [`VirtualDisk::raw_scsi`].
///
/// **Not tested** with a disk that takes commands: Windows answers with
/// `ERROR_BAD_COMMAND` for the local disks that the tests of this crate have.
///
/// ```no_run
/// # fn main() -> virtdisk_rs::Result<()> {
/// # let disk = virtdisk_rs::VirtualDisk::open("disk.vhdx").open()?;
/// // INQUIRY, for 36 bytes of data.
/// let (mut data, mut sense) = ([0; 36], [0; 18]);
/// let response = disk
///     .raw_scsi(&[0x12, 0, 0, 0, 36, 0])
///     .data_in(&mut data)
///     .sense(&mut sense)
///     .send()?;
/// println!("status {}: {data:?}", response.scsi_status);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[must_use = "nothing is sent until `send` is called"]
pub struct RawScsi<'a> {
    disk: &'a VirtualDisk,
    cdb: &'a [u8],
    data: ScsiData<'a>,
    sense: &'a mut [u8],
    srb_flags: u32,
    rsvd_handle: bool,
}

/// What a SCSI command transfers.
#[derive(Debug)]
enum ScsiData<'a> {
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

// The `SRB_FLAGS_*` values for the direction of the data.
const SRB_FLAGS_DATA_IN: u32 = 0x40;
const SRB_FLAGS_DATA_OUT: u32 = 0x80;

/// The field for the command in the messages of the protocol for shared disks
/// (`SVHDX_TUNNEL_SCSI_REQUEST` in MS-RSVD).
const RSVD_CDB_LENGTH: u8 = 16;

impl<'a> RawScsi<'a> {
    /// The command reads from the disk into `buffer`.
    pub fn data_in(mut self, buffer: &'a mut [u8]) -> Self {
        self.data = ScsiData::In(buffer);
        self
    }

    /// The command writes `data` to the disk.
    pub fn data_out(mut self, data: &'a [u8]) -> Self {
        self.data = ScsiData::Out(data);
        self
    }

    /// Where the disk puts the sense data, which says why a command failed.
    pub fn sense(mut self, buffer: &'a mut [u8]) -> Self {
        self.sense = buffer;
        self
    }

    /// More `SRB_FLAGS_*` values of `srb.h`. The ones for the direction of the
    /// data are set by [`data_in`](Self::data_in) and
    /// [`data_out`](Self::data_out), and aren't allowed here.
    pub fn srb_flags(mut self, flags: u32) -> Self {
        self.srb_flags = flags;
        self
    }

    /// Send the command over the protocol for shared disks on a file server
    /// (RSVD), for a handle that was opened that way. Its command descriptor
    /// block can have at most 16 bytes then.
    pub fn rsvd_handle(mut self, rsvd_handle: bool) -> Self {
        self.rsvd_handle = rsvd_handle;
        self
    }

    /// Sends the command. Success only means that the disk got it:
    /// [`ScsiResponse::scsi_status`] tells how the command itself went.
    pub fn send(self) -> Result<ScsiResponse> {
        let invalid = |what| Error::with_detail(codes::E_INVALIDARG, what);
        let cdb_length = self.cdb.len().try_into();
        let cdb_length = cdb_length.map_err(|_| invalid("the CDB is too long"))?;
        // Windows copies a longer one over the end of its memory.
        if self.rsvd_handle && cdb_length > RSVD_CDB_LENGTH {
            return Err(invalid("the CDB is too long for a shared disk"));
        }
        let sense_length = self.sense.len().try_into();
        let sense_length = sense_length.map_err(|_| invalid("the sense buffer is too long"))?;
        if self.srb_flags & (SRB_FLAGS_DATA_IN | SRB_FLAGS_DATA_OUT) != 0 {
            return Err(invalid("the SRB flags have a direction"));
        }
        let (direction, buffer, length) = match self.data {
            ScsiData::None => (0, core::ptr::null_mut(), 0),
            ScsiData::In(buffer) => (SRB_FLAGS_DATA_IN, buffer.as_mut_ptr(), buffer.len()),
            // The API only reads from this one.
            ScsiData::Out(data) => (SRB_FLAGS_DATA_OUT, data.as_ptr().cast_mut(), data.len()),
        };
        let length = length.try_into();
        let length = length.map_err(|_| invalid("the data buffer is too long"))?;
        let mut parameters = sys::RAW_SCSI_VIRTUAL_DISK_PARAMETERS {
            Version: sys::RAW_SCSI_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1 = sys::RAW_SCSI_VIRTUAL_DISK_PARAMETERS_0_0 {
            RSVDHandle: self.rsvd_handle.into(),
            DataIn: (direction == SRB_FLAGS_DATA_IN).into(),
            CdbLength: cdb_length,
            SenseInfoLength: sense_length,
            SrbFlags: self.srb_flags | direction,
            DataTransferLength: length,
            DataBuffer: buffer.cast(),
            SenseInfo: self.sense.as_mut_ptr(),
            Cdb: self.cdb.as_ptr().cast_mut(),
        };
        let mut response = sys::RAW_SCSI_VIRTUAL_DISK_RESPONSE::default();
        // SAFETY: the handle is valid; every buffer is valid for the length
        // passed with it, and the CDB and data-out buffers are only read.
        check(unsafe {
            sys::RawSCSIVirtualDisk(
                self.disk.raw(),
                &parameters,
                sys::RAW_SCSI_VIRTUAL_DISK_FLAG_NONE,
                &mut response,
            )
        })?;
        // SAFETY: a version 1 request gets a version 1 response.
        let response = unsafe { response.Anonymous.Version1 };
        Ok(ScsiResponse {
            scsi_status: response.ScsiStatus,
            sense_length: response.SenseInfoLength,
            data_length: response.DataTransferLength,
        })
    }
}

/// The result of a [`VirtualDisk::raw_scsi`] command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ScsiResponse {
    /// How the command went: an `SRB_STATUS_*` value of `srb.h`, such as 1
    /// (`SRB_STATUS_SUCCESS`).
    pub scsi_status: u8,
    /// How many bytes of sense data were written.
    pub sense_length: u8,
    /// How many bytes were transferred.
    pub data_length: u32,
}

/// Options for [`VirtualDisk::open`].
///
/// By default the disk opens read-write with the newer parameters of
/// `OpenVirtualDisk`, which most operations work with.
/// [`access`](Self::access) and [`rw_depth`](Self::rw_depth) switch to the
/// older ones, which [`Merge::Depth`] needs. The two can't be combined with the
/// other options, except for [`flags`](Self::flags) and
/// [`storage_type`](Self::storage_type).
///
/// An ISO image is read-only: open it with [`read_only`](Self::read_only), and
/// attach it with [`AttachFlags::READ_ONLY`].
#[derive(Clone, Debug)]
#[must_use = "nothing is opened until `open` is called"]
pub struct OpenOptions {
    path: PathBuf,
    storage: Option<StorageType>,
    flags: OpenFlags,
    access: Option<AccessMask>,
    rw_depth: Option<u32>,
    read_only: bool,
    info_only: bool,
    resiliency_guid: Option<Guid>,
    snapshot_id: Option<Guid>,
}

impl OpenOptions {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            storage: None,
            flags: OpenFlags::empty(),
            access: None,
            rw_depth: None,
            read_only: false,
            info_only: false,
            resiliency_guid: None,
            snapshot_id: None,
        }
    }

    /// The disk's storage type. Without it, Windows goes by the file's extension,
    /// and fails with `ERROR_VIRTDISK_PROVIDER_NOT_FOUND` if it doesn't know that.
    pub fn storage_type(mut self, storage: StorageType) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Open flags.
    pub fn flags(mut self, flags: OpenFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Open read-only.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Open only to read information, which works even while another
    /// process has the disk open.
    pub fn info_only(mut self, info_only: bool) -> Self {
        self.info_only = info_only;
        self
    }

    /// The resiliency GUID, for a shared disk.
    pub fn resiliency_guid(mut self, guid: Guid) -> Self {
        self.resiliency_guid = Some(guid);
        self
    }

    /// Open a snapshot of a VHD set. One that was
    /// [taken](VirtualDisk::take_snapshot) read-only opens only with
    /// [`read_only`](Self::read_only), and a writable one only without it.
    /// Otherwise Windows says that there is no such snapshot.
    pub fn snapshot_id(mut self, snapshot: Guid) -> Self {
        self.snapshot_id = Some(snapshot);
        self
    }

    /// Open with the older parameters and this access mask. An ISO file takes
    /// only the flags in [`AccessMask::READ`].
    pub fn access(mut self, access: AccessMask) -> Self {
        self.access = Some(access);
        self
    }

    /// Open with the older parameters, read-write for `depth` levels of a
    /// differencing chain. Merging a VHD needs at least the merge depth + 1.
    pub fn rw_depth(mut self, depth: u32) -> Self {
        self.rw_depth = Some(depth);
        self
    }

    /// Opens the disk.
    pub fn open(&self) -> Result<VirtualDisk> {
        let path = wide_path(&self.path)?;
        let storage = self.storage.unwrap_or_default();
        // Only a VHD set has snapshots.
        let format = match self.snapshot_id {
            Some(_) => DiskFormat::VhdSet,
            None => format_of(storage, &path),
        };
        check_locators(self.flags, format)?;
        let storage = storage_type(storage);
        let newer = self.read_only
            || self.info_only
            || self.resiliency_guid.is_some()
            || self.snapshot_id.is_some();
        let older = self.access.is_some() || self.rw_depth.is_some();
        if newer && older {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "access and rw_depth can't be combined with read_only, info_only, resiliency_guid or snapshot_id",
            ));
        }
        let mut parameters = sys::OPEN_VIRTUAL_DISK_PARAMETERS::default();
        let access = if older {
            let access = self.access.unwrap_or(AccessMask::ALL);
            // Windows refuses the other flags to write, but not this one.
            if format == DiskFormat::Iso && access.contains(AccessMask::METAOPS) {
                return Err(Error::with_detail(
                    codes::E_INVALIDARG,
                    "an ISO file is read-only",
                ));
            }
            parameters.Version = sys::OPEN_VIRTUAL_DISK_VERSION_1;
            parameters.Anonymous.Version1.RWDepth = self
                .rw_depth
                .unwrap_or(sys::OPEN_VIRTUAL_DISK_RW_DEPTH_DEFAULT);
            access.bits() as i32
        } else {
            parameters.Version = if self.snapshot_id.is_some() {
                sys::OPEN_VIRTUAL_DISK_VERSION_3
            } else {
                sys::OPEN_VIRTUAL_DISK_VERSION_2
            };
            parameters.Anonymous.Version3 = sys::OPEN_VIRTUAL_DISK_PARAMETERS_0_2 {
                GetInfoOnly: self.info_only.into(),
                ReadOnly: self.read_only.into(),
                ResiliencyGuid: guid(self.resiliency_guid.unwrap_or(Guid::NIL)),
                SnapshotId: guid(self.snapshot_id.unwrap_or(Guid::NIL)),
            };
            sys::VIRTUAL_DISK_ACCESS_NONE
        };
        let mut handle: HANDLE = core::ptr::null_mut();
        // SAFETY: every pointer is valid for the call; on success the handle
        // is ours to own.
        check(unsafe {
            sys::OpenVirtualDisk(
                &storage,
                path.as_ptr(),
                access,
                self.flags.bits() as i32,
                &parameters,
                &mut handle,
            )
        })?;
        // SAFETY: the call succeeded, so the handle is valid and owned by us.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(VirtualDisk { handle })
    }
}

/// Options for [`VirtualDisk::create`].
///
/// A new disk needs a [`size`](Self::size), a [`parent`](Self::parent)
/// (a differencing disk) or a [`source`](Self::source) to copy. The format
/// follows the file's extension unless [`storage_type`](Self::storage_type)
/// says otherwise.
///
/// A VHD set (`.vhds`) keeps its data in a file next to it, whose name is made
/// up, and which is created as well.
#[derive(Clone, Debug)]
#[must_use = "nothing is created until `create` is called"]
pub struct CreateOptions {
    path: PathBuf,
    storage: Option<StorageType>,
    flags: CreateFlags,
    size: u64,
    block_size: u32,
    sector_size: u32,
    physical_sector_size: u32,
    unique_id: Option<Guid>,
    parent: Option<(PathBuf, Option<StorageType>)>,
    source: Option<(PathBuf, Option<StorageType>)>,
    open_flags: OpenFlags,
    resiliency_guid: Option<Guid>,
    source_limit: Option<SourceLimit>,
    backing_storage: Option<StorageType>,
    pmem_address_abstraction: Option<Guid>,
    data_alignment: u64,
    security: Option<SecurityDescriptor>,
}

impl CreateOptions {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            storage: None,
            flags: CreateFlags::empty(),
            size: 0,
            block_size: 0,
            sector_size: 0,
            physical_sector_size: 0,
            unique_id: None,
            parent: None,
            source: None,
            open_flags: OpenFlags::empty(),
            resiliency_guid: None,
            source_limit: None,
            backing_storage: None,
            pmem_address_abstraction: None,
            data_alignment: 0,
            security: None,
        }
    }

    /// The new disk's storage type, if not the one its extension names.
    pub fn storage_type(mut self, storage: StorageType) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Create flags.
    pub fn flags(mut self, flags: CreateFlags) -> Self {
        self.flags = flags;
        self
    }

    /// The virtual size in bytes: at least 3 MiB, and a multiple of the sector
    /// size. A differencing disk has the size of its parent, and this must stay
    /// 0. A copy has the size of its source when this is 0, and can be larger.
    pub fn size(mut self, bytes: u64) -> Self {
        self.size = bytes;
        self
    }

    /// The block size in bytes; 0 picks the format's default. A VHDX can have
    /// 1 to 256 MiB, a power of two, and a VHD 512 KiB or 2 MiB.
    pub fn block_size(mut self, bytes: u32) -> Self {
        self.block_size = bytes;
        self
    }

    /// The logical sector size, 512 or 4096; 0 picks the default.
    pub fn sector_size(mut self, bytes: u32) -> Self {
        self.sector_size = bytes;
        self
    }

    /// The physical sector size; 0 picks the default. It's 512 or 4096 for a VHDX
    /// file, and always 512 for a `.vhd`.
    pub fn physical_sector_size(mut self, bytes: u32) -> Self {
        self.physical_sector_size = bytes;
        self
    }

    /// The disk's unique ID; a new one is generated without it.
    pub fn unique_id(mut self, id: Guid) -> Self {
        self.unique_id = Some(id);
        self
    }

    /// Makes a differencing disk over the virtual disk file `parent`, which must
    /// not change any more: not even attaching it with write access is safe for
    /// the disks over it.
    ///
    /// Not for VHD sets: Windows creates one, which then can't be opened.
    pub fn parent(mut self, parent: impl AsRef<Path>) -> Self {
        self.parent = Some((parent.as_ref().to_owned(), None));
        self
    }

    /// Makes a differencing disk over a parent of a given storage type.
    pub fn parent_with_type(mut self, parent: impl AsRef<Path>, storage: StorageType) -> Self {
        self.parent = Some((parent.as_ref().to_owned(), Some(storage)));
        self
    }

    /// Fills the new disk with a copy of `source`: a virtual disk file, or a
    /// physical disk such as `\\.\PhysicalDrive1`, which should be created with
    /// [`CreateFlags::PREVENT_WRITES_TO_SOURCE_DISK`].
    ///
    /// An ISO file can't be the source, as Windows doesn't handle that: this fails
    /// with `ERROR_NOT_SUPPORTED`.
    pub fn source(mut self, source: impl AsRef<Path>) -> Self {
        self.source = Some((source.as_ref().to_owned(), None));
        self
    }

    /// Fills the new disk with a copy of a source of a given storage type.
    pub fn source_with_type(mut self, source: impl AsRef<Path>, storage: StorageType) -> Self {
        self.source = Some((source.as_ref().to_owned(), Some(storage)));
        self
    }

    /// Flags for opening the new disk.
    pub fn open_flags(mut self, flags: OpenFlags) -> Self {
        self.open_flags = flags;
        self
    }

    /// The resiliency GUID, for a shared disk.
    pub fn resiliency_guid(mut self, guid: Guid) -> Self {
        self.resiliency_guid = Some(guid);
        self
    }

    /// Copies only what changed in the source since this change tracking ID,
    /// which [`VirtualDisk::change_tracking`] had then. The new disk needs a
    /// [`parent`](Self::parent) with everything else, such as a copy of the
    /// source from that time.
    pub fn source_changes_since(mut self, change_tracking_id: &str) -> Self {
        self.source_limit = Some(SourceLimit::ChangesSince(change_tracking_id.to_owned()));
        self
    }

    /// Copies only what the disks above `base` hold, where `base` is a file in
    /// the source's differencing chain. The new disk needs `base`, or a copy of
    /// it, as its [`parent`](Self::parent).
    pub fn source_above(mut self, base: impl AsRef<Path>) -> Self {
        self.source_limit = Some(SourceLimit::Above(base.as_ref().to_owned()));
        self
    }

    /// The storage type of a VHD set's backing files.
    pub fn backing_storage_type(mut self, storage: StorageType) -> Self {
        self.backing_storage = Some(storage);
        self
    }

    /// The address abstraction type of a persistent memory disk, such as
    /// `18633bfc-1735-4217-8ac9-17239282d3f8` for the block translation table
    /// (BTT). Nothing of it shows in the disk afterwards.
    pub fn pmem_address_abstraction(mut self, abstraction: Guid) -> Self {
        self.pmem_address_abstraction = Some(abstraction);
        self
    }

    /// The data alignment in bytes; 0 picks the default. The only other one that
    /// Windows Server 2022 and 2025 take is 1 GiB, and only for dynamic VHDX
    /// files. It doesn't change where in the file the data is.
    pub fn data_alignment(mut self, bytes: u64) -> Self {
        self.data_alignment = bytes;
        self
    }

    /// The security descriptor of the new disk's file.
    pub fn security_descriptor(mut self, security: &SecurityDescriptor) -> Self {
        self.security = Some(security.clone());
        self
    }

    /// Creates the disk and returns it open.
    ///
    /// Fails with `ERROR_FILE_EXISTS` if there is a file already, which isn't
    /// touched.
    pub fn create(&self) -> Result<VirtualDisk> {
        let mut handle: HANDLE = core::ptr::null_mut();
        check(
            self.parameters()?
                .create(core::ptr::null_mut(), &mut handle),
        )?;
        // SAFETY: the call succeeded, so the handle is valid and owned by us.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(VirtualDisk { handle })
    }

    /// [`create`](Self::create) in the background, for disks that take a while:
    /// fixed ones and copies. [`Operation::wait`] returns the disk.
    pub fn create_async(&self) -> Result<Operation<VirtualDisk>> {
        Operation::create(self.parameters()?, |parameters, overlapped, handle| {
            parameters.create(overlapped, handle)
        })
    }

    fn parameters(&self) -> Result<CreateParameters> {
        let path = wide_path(&self.path)?;
        let storage = self.storage;
        let storage = storage.unwrap_or_else(|| StorageType::for_path(&self.path));
        let format = format_of(storage, &path);
        check_locators(self.open_flags, format)?;
        let mut flags = self.flags;
        // Without any file for the data, Windows writes past the end of its memory.
        let with_data =
            CreateFlags::CREATE_BACKING_STORAGE | CreateFlags::VHD_SET_USE_ORIGINAL_BACKING_STORAGE;
        if format == DiskFormat::VhdSet && !flags.intersects(with_data) {
            flags |= CreateFlags::CREATE_BACKING_STORAGE;
        }
        let wide = |side: &Option<(PathBuf, Option<StorageType>)>| {
            side.as_ref().map(|(path, _)| wide_path(path)).transpose()
        };
        let side_type = |side: &Option<(PathBuf, Option<StorageType>)>| {
            let storage = side.as_ref().and_then(|(_, storage)| *storage);
            storage_type(storage.unwrap_or_default())
        };
        let source_limit = match &self.source_limit {
            None => None,
            Some(SourceLimit::ChangesSince(id)) => {
                flags |= CreateFlags::USE_CHANGE_TRACKING_SOURCE_LIMIT;
                Some(wide::argument(id)?)
            }
            Some(SourceLimit::Above(path)) => {
                flags -= CreateFlags::USE_CHANGE_TRACKING_SOURCE_LIMIT;
                Some(wide_path(path)?)
            }
        };
        let texts = [wide(&self.parent)?, wide(&self.source)?, source_limit];
        if let (Some((_, storage)), Some(path)) = (&self.source, &texts[1]) {
            // Windows doesn't handle it on any version.
            if format_of(storage.unwrap_or_default(), path) == DiskFormat::Iso {
                return Err(Error::with_detail(
                    codes::ERROR_NOT_SUPPORTED,
                    "an ISO file can't be the source",
                ));
            }
        }

        let mut parameters = sys::CREATE_VIRTUAL_DISK_PARAMETERS {
            Version: if self.pmem_address_abstraction.is_some() || self.data_alignment != 0 {
                sys::CREATE_VIRTUAL_DISK_VERSION_4
            } else if self.source_limit.is_some() || self.backing_storage.is_some() {
                sys::CREATE_VIRTUAL_DISK_VERSION_3
            } else {
                sys::CREATE_VIRTUAL_DISK_VERSION_2
            },
            ..Default::default()
        };
        // Versions 2 to 4 share their leading fields, so filling the
        // version 4 layout fills whichever version is declared.
        parameters.Anonymous.Version4 = sys::CREATE_VIRTUAL_DISK_PARAMETERS_0_3 {
            UniqueId: guid(self.unique_id.unwrap_or(Guid::NIL)),
            MaximumSize: self.size,
            BlockSizeInBytes: self.block_size,
            SectorSizeInBytes: self.sector_size,
            PhysicalSectorSizeInBytes: self.physical_sector_size,
            ParentPath: opt_ptr(&texts[0]),
            SourcePath: opt_ptr(&texts[1]),
            OpenFlags: self.open_flags.bits() as i32,
            ParentVirtualStorageType: side_type(&self.parent),
            SourceVirtualStorageType: side_type(&self.source),
            ResiliencyGuid: guid(self.resiliency_guid.unwrap_or(Guid::NIL)),
            SourceLimitPath: opt_ptr(&texts[2]),
            BackingStorageType: storage_type(self.backing_storage.unwrap_or_default()),
            PmemAddressAbstractionType: guid(self.pmem_address_abstraction.unwrap_or(Guid::NIL)),
            DataAlignment: self.data_alignment,
        };
        Ok(CreateParameters {
            storage: storage_type(storage),
            path,
            security: self.security.clone(),
            flags,
            parameters,
            _texts: texts,
        })
    }
}

/// The format that Windows goes by if it gets this type and this path, whose
/// extension counts if the type has no format, or one of another vendor.
fn format_of(storage: StorageType, path: &[u16]) -> DiskFormat {
    let id = storage.format.device_id();
    if id == DiskFormat::Detect.device_id() || storage.vendor != VENDOR_MICROSOFT {
        DiskFormat::from_extension(Path::new(&wide::os_from_wide(path)))
    } else {
        DiskFormat::from_device_id(id)
    }
}

/// Refuses to open a VHD set without the relative paths in it, as there are no
/// others, and Windows doesn't say so.
fn check_locators(flags: OpenFlags, format: DiskFormat) -> Result<()> {
    let ignored = flags.contains(OpenFlags::IGNORE_RELATIVE_PARENT_LOCATOR);
    if ignored && format == DiskFormat::VhdSet {
        return Err(Error::with_detail(
            codes::E_INVALIDARG,
            "a VHD set has only relative paths",
        ));
    }
    Ok(())
}

/// What a source is copied down to.
#[derive(Clone, Debug)]
enum SourceLimit {
    ChangesSince(String),
    Above(PathBuf),
}

/// The arguments of `CreateVirtualDisk`.
struct CreateParameters {
    storage: sys::VIRTUAL_STORAGE_TYPE,
    path: Vec<u16>,
    security: Option<SecurityDescriptor>,
    flags: CreateFlags,
    parameters: sys::CREATE_VIRTUAL_DISK_PARAMETERS,
    /// The texts that `parameters` points to.
    _texts: [Option<Vec<u16>>; 3],
}

impl CreateParameters {
    /// Creates the disk, in the background with an `overlapped` that isn't
    /// null. Both have to stay where they are until that is done.
    fn create(&self, overlapped: *mut OVERLAPPED, handle: &mut HANDLE) -> WIN32_ERROR {
        let security = self.security.as_ref();
        // SAFETY: the strings are NUL-terminated, and every pointer is valid
        // until the disk is created.
        unsafe {
            sys::CreateVirtualDisk(
                &self.storage,
                self.path.as_ptr(),
                sys::VIRTUAL_DISK_ACCESS_NONE,
                security.map_or(core::ptr::null_mut(), SecurityDescriptor::as_ptr),
                self.flags.bits() as i32,
                0,
                &self.parameters,
                overlapped,
                handle,
            )
        }
    }
}

/// Options for [`VirtualDisk::attach`].
#[derive(Clone, Debug)]
#[must_use = "nothing is attached until `attach` is called on the options"]
pub struct AttachOptions<'a> {
    pub(crate) disk: &'a VirtualDisk,
    pub(crate) flags: AttachFlags,
    pub(crate) security: Option<&'a SecurityDescriptor>,
    pub(crate) range: Option<Range<u64>>,
    cache_mode: Option<CacheMode>,
}

impl<'a> AttachOptions<'a> {
    /// Attach flags.
    pub fn flags(mut self, flags: AttachFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Who can use the volumes on the disk. Without it, that's who can use the
    /// disk's file. A volume has this access list from shortly after it came
    /// online, and the one that Windows gives to volumes before that.
    ///
    /// The disk device itself always has the access list that Windows gives to
    /// disks. The files on a volume have their own lists too, and both count.
    /// Keep administrators on this one, or the functions here that need the
    /// volume fail even for them.
    pub fn security_descriptor(mut self, security: &'a SecurityDescriptor) -> Self {
        self.security = Some(security);
        self
    }

    /// Attach only the bytes in `range`, as a disk of that size. Windows only
    /// does it together with [`AttachFlags::NON_PNP`].
    pub fn restricted_range(mut self, range: Range<u64>) -> Self {
        self.range = Some(range);
        self
    }

    /// How the host caches writes to the disk, which Windows doesn't document.
    /// Without this, it's [`CacheMode::CACHE_METADATA`].
    ///
    /// Attaching the disk then uses `IOCTL_STORAGE_SURFACE_VIRTUAL_DISK` instead
    /// of `AttachVirtualDisk`.
    pub fn cache_mode(mut self, cache_mode: CacheMode) -> Self {
        self.cache_mode = Some(cache_mode);
        self
    }

    /// Attaches the disk. It stays attached while its handle is open, or
    /// until detached with [`AttachFlags::PERMANENT_LIFETIME`].
    ///
    /// Windows can leave the disk offline, where its volumes don't show up:
    /// [`Disk::set_online`](crate::Disk::set_online) says when.
    pub fn attach(&self) -> Result<()> {
        if let Some(range) = &self.range {
            if range.is_empty() {
                return Err(Error::with_detail(
                    codes::E_INVALIDARG,
                    "the range to attach is empty",
                ));
            }
        }
        if let Some(cache_mode) = self.cache_mode {
            return self.attach_with(cache_mode);
        }
        let mut parameters = sys::ATTACH_VIRTUAL_DISK_PARAMETERS::default();
        let mut flags = self.flags;
        match &self.range {
            Some(range) => {
                parameters.Version = sys::ATTACH_VIRTUAL_DISK_VERSION_2;
                parameters.Anonymous.Version2.RestrictedOffset = range.start;
                parameters.Anonymous.Version2.RestrictedLength = range.end - range.start;
                flags |= AttachFlags::RESTRICTED_RANGE;
            }
            None => parameters.Version = sys::ATTACH_VIRTUAL_DISK_VERSION_1,
        }
        let security = self
            .security
            .map_or(core::ptr::null_mut(), |sd| sd.as_ptr());
        // SAFETY: the handle is valid and every pointer is valid for the call.
        check(unsafe {
            sys::AttachVirtualDisk(
                self.disk.raw(),
                security,
                flags.bits() as i32,
                0,
                &parameters,
                core::ptr::null(),
            )
        })
    }
}

/// The files of every virtual disk attached to the host, such as
/// `C:\VMs\disk.vhdx`. Use [`VirtualDisk::physical_path`] for the disk
/// device an open disk is attached as.
pub fn attached_virtual_disks() -> Result<Vec<PathBuf>> {
    let mut buffer: Vec<u16> = vec![0; 1024];
    loop {
        let mut bytes = (buffer.len() * 2) as u32;
        // SAFETY: the buffer is writable for `bytes` bytes.
        let code =
            unsafe { sys::GetAllAttachedVirtualDiskPhysicalPaths(&mut bytes, buffer.as_mut_ptr()) };
        if too_small(code) && bytes as usize > buffer.len() * 2 {
            buffer.resize((bytes as usize).div_ceil(2), 0);
            continue;
        }
        check(code)?;
        let used = (bytes as usize / 2).min(buffer.len());
        return Ok(split_wide(&buffer[..used])
            .map(|path| PathBuf::from(wide::os_from_wide(path)))
            .collect());
    }
}
