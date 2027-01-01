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

use crate::flags::{
    AccessMask, AttachFlags, CompactFlags, CreateFlags, MirrorFlags, OpenFlags, ResizeFlags,
};
use crate::operation::Operation;
use crate::sys::{check, guid, opt_ptr, split_wide, storage_type, too_small, wide_path, wide_str};
use crate::types::StorageType;

/// An open virtual disk: a VHD, VHDX, VHD set or ISO file. The handle closes
/// on drop.
///
/// # Ownership
///
/// A disk attached without [`AttachFlags::PERMANENT_LIFETIME`] detaches when
/// its last handle closes, so dropping the `VirtualDisk` detaches it. To keep
/// it attached, attach it with that flag, or give up the handle with
/// [`IntoRawHandle::into_raw_handle`](std::os::windows::io::IntoRawHandle)
/// and close it later. [`FromRawHandle`](std::os::windows::io::FromRawHandle)
/// and [`from_handle`](Self::from_handle) take over a handle, and
/// [`borrow`](Self::borrow) wraps one the caller doesn't own without ever
/// closing it.
///
/// ```no_run
/// # fn main() -> winerror_rs::Result<()> {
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

    /// Starts creating a virtual disk. Call [`CreateOptions::create`] to
    /// create it.
    pub fn create<'a>(path: impl AsRef<Path>) -> CreateOptions<'a> {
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
        }
    }

    /// Detaches the disk from the host.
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

    /// Adds a parent to a disk opened with [`OpenFlags::CUSTOM_DIFF_CHAIN`],
    /// one level up the chain at a time.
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
    pub fn compact_async(&self, flags: CompactFlags) -> Result<Operation<'_>> {
        let parameters = sys::COMPACT_VIRTUAL_DISK_PARAMETERS {
            Version: sys::COMPACT_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        Operation::start(self, parameters, |parameters, overlapped| {
            // SAFETY: the handle is valid, and the parameters and the
            // OVERLAPPED stay where they are until the operation has finished.
            unsafe {
                sys::CompactVirtualDisk(self.raw(), flags.bits() as i32, parameters, overlapped)
            }
        })
    }

    /// Merges a differencing disk into its parents.
    pub fn merge(&self, merge: Merge) -> Result<()> {
        self.merge_async(merge)?.wait()
    }

    /// [`merge`](Self::merge) in the background.
    pub fn merge_async(&self, merge: Merge) -> Result<Operation<'_>> {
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
        Operation::start(self, parameters, |parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe {
                sys::MergeVirtualDisk(
                    self.raw(),
                    sys::MERGE_VIRTUAL_DISK_FLAG_NONE,
                    parameters,
                    overlapped,
                )
            }
        })
    }

    /// Grows a detached fixed or dynamic disk to `new_size` bytes. It makes
    /// the differencing disks over this one useless.
    ///
    /// [`resize`](Self::resize) does the same, and can also shrink a disk.
    pub fn expand(&self, new_size: u64) -> Result<()> {
        self.expand_async(new_size)?.wait()
    }

    /// [`expand`](Self::expand) in the background.
    pub fn expand_async(&self, new_size: u64) -> Result<Operation<'_>> {
        let mut parameters = sys::EXPAND_VIRTUAL_DISK_PARAMETERS {
            Version: sys::EXPAND_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.NewSize = new_size;
        Operation::start(self, parameters, |parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe {
                sys::ExpandVirtualDisk(
                    self.raw(),
                    sys::EXPAND_VIRTUAL_DISK_FLAG_NONE,
                    parameters,
                    overlapped,
                )
            }
        })
    }

    /// Grows a disk to `new_size` bytes, or shrinks one in a VHDX file. A size
    /// before the end of the last partition is an error, unless `flags` allow
    /// it. The size must be 0 with
    /// [`ResizeFlags::RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE`].
    pub fn resize(&self, new_size: u64, flags: ResizeFlags) -> Result<()> {
        self.resize_async(new_size, flags)?.wait()
    }

    /// [`resize`](Self::resize) in the background.
    pub fn resize_async(&self, new_size: u64, flags: ResizeFlags) -> Result<Operation<'_>> {
        let mut parameters = sys::RESIZE_VIRTUAL_DISK_PARAMETERS {
            Version: sys::RESIZE_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.NewSize = new_size;
        Operation::start(self, parameters, |parameters, overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe {
                sys::ResizeVirtualDisk(self.raw(), flags.bits() as i32, parameters, overlapped)
            }
        })
    }

    /// Starts mirroring the disk into the file `mirror`. The operation keeps
    /// running once the copy is complete, and writes go to both files, until
    /// [`break_mirror`](Self::break_mirror) switches the disk to the mirror.
    /// Cancelling the operation keeps the original file.
    ///
    /// The copy is complete once the current value of
    /// [`Operation::progress`] is the total one.
    pub fn mirror(&self, mirror: impl AsRef<Path>, flags: MirrorFlags) -> Result<Operation<'_>> {
        let path = wide_path(mirror.as_ref())?;
        let mut parameters = sys::MIRROR_VIRTUAL_DISK_PARAMETERS {
            Version: sys::MIRROR_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        // The path's buffer moves with `path` into the operation, so the
        // pointer stays valid until the operation finishes.
        parameters.Anonymous.Version1.MirrorVirtualDiskPath = path.as_ptr();
        Operation::start(self, (parameters, path), |(parameters, _), overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe {
                sys::MirrorVirtualDisk(self.raw(), flags.bits() as i32, parameters, overlapped)
            }
        })
    }

    /// Stops a mirror started with [`mirror`](Self::mirror) and makes the
    /// mirror the disk's file.
    pub fn break_mirror(&self) -> Result<()> {
        // SAFETY: the handle is valid for the lifetime of self.
        check(unsafe { sys::BreakMirrorVirtualDisk(self.raw()) })
    }

    /// Starts copying the disk into the file `path`, or into an existing file
    /// there if `existing_file`. The operation keeps running once the copy is
    /// complete, until [`complete_fork`](Self::complete_fork) switches the disk
    /// to the copy. The original file stays as it was then.
    ///
    /// The copy is complete once the current value of
    /// [`Operation::progress`] is the total one. It needs a disk opened without
    /// [`OpenOptions::access`] and [`OpenOptions::rw_depth`].
    pub fn fork(&self, path: impl AsRef<Path>, existing_file: bool) -> Result<Operation<'_>> {
        let path = wide_path(path.as_ref())?;
        let flags = if existing_file {
            sys::FORK_VIRTUAL_DISK_FLAG_EXISTING_FILE
        } else {
            sys::FORK_VIRTUAL_DISK_FLAG_NONE
        };
        let mut parameters = sys::FORK_VIRTUAL_DISK_PARAMETERS {
            Version: sys::FORK_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        // As in `mirror`, the path's buffer lives as long as the operation.
        parameters.Anonymous.Version1.ForkedVirtualDiskPath = path.as_ptr();
        Operation::start(self, (parameters, path), |(parameters, _), overlapped| {
            // SAFETY: as in `compact_async`.
            unsafe { sys::ForkVirtualDisk(self.raw(), flags, parameters, overlapped) }
        })
    }

    /// Completes a fork started with [`fork`](Self::fork): the disk goes on in
    /// the new file.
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
        let since = wide_str(since)?;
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
                break;
            }
            offset += processed;
        }
        Ok(changes)
    }

    /// Sends a SCSI command, the bytes of a command descriptor block (`cdb`),
    /// straight to the disk.
    ///
    /// Success only means that the disk got the command:
    /// [`ScsiResponse::scsi_status`] tells how the command itself went.
    /// `srb_flags` are the `SRB_FLAGS_*` values of `srb.h`. `rsvd_handle`
    /// sends the command over the protocol for shared disks on a file server
    /// (RSVD), for a handle that was opened that way.
    ///
    /// **Not tested** with a disk that takes commands: Windows answers with
    /// `ERROR_BAD_COMMAND` for the local disks that the tests of this crate
    /// have.
    pub fn raw_scsi(
        &self,
        cdb: &[u8],
        data: ScsiData<'_>,
        sense: &mut [u8],
        srb_flags: u32,
        rsvd_handle: bool,
    ) -> Result<ScsiResponse> {
        let too_long =
            |what: &str| Error::with_detail(codes::E_INVALIDARG, format!("the {what} is too long"));
        let cdb_length = u8::try_from(cdb.len()).map_err(|_| too_long("CDB"))?;
        let sense_length = u8::try_from(sense.len()).map_err(|_| too_long("sense buffer"))?;
        let (data_in, buffer, length) = match data {
            ScsiData::None => (0, core::ptr::null_mut(), 0),
            ScsiData::In(buffer) => (1, buffer.as_mut_ptr(), buffer.len()),
            // The API only reads from a data-out buffer.
            ScsiData::Out(buffer) => (0, buffer.as_ptr().cast_mut(), buffer.len()),
        };
        let length = u32::try_from(length).map_err(|_| too_long("data buffer"))?;
        let mut parameters = sys::RAW_SCSI_VIRTUAL_DISK_PARAMETERS {
            Version: sys::RAW_SCSI_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1 = sys::RAW_SCSI_VIRTUAL_DISK_PARAMETERS_0_0 {
            RSVDHandle: rsvd_handle.into(),
            DataIn: data_in,
            CdbLength: cdb_length,
            SenseInfoLength: sense_length,
            SrbFlags: srb_flags,
            DataTransferLength: length,
            DataBuffer: buffer.cast(),
            SenseInfo: sense.as_mut_ptr(),
            Cdb: cdb.as_ptr().cast_mut(),
        };
        let mut response = sys::RAW_SCSI_VIRTUAL_DISK_RESPONSE::default();
        // SAFETY: the handle is valid; every buffer is valid for the length
        // passed with it, and the CDB and data-out buffers are only read.
        check(unsafe {
            sys::RawSCSIVirtualDisk(
                self.raw(),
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

/// How far a [`VirtualDisk::merge`] reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

/// The data stage of a [`VirtualDisk::raw_scsi`] command.
#[derive(Debug)]
pub enum ScsiData<'a> {
    /// The command transfers no data.
    None,
    /// The command reads from the disk into the buffer.
    In(&'a mut [u8]),
    /// The command writes the buffer to the disk.
    Out(&'a [u8]),
}

/// The result of a [`VirtualDisk::raw_scsi`] command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

    /// The disk's storage type. Without it the API works it out.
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

    /// Open with the older parameters and this access mask.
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
        let storage = storage_type(self.storage.unwrap_or_default());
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
            parameters.Version = sys::OPEN_VIRTUAL_DISK_VERSION_1;
            parameters.Anonymous.Version1.RWDepth = self
                .rw_depth
                .unwrap_or(sys::OPEN_VIRTUAL_DISK_RW_DEPTH_DEFAULT);
            self.access.unwrap_or(AccessMask::ALL).bits() as i32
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
#[derive(Clone, Debug, Default)]
pub struct CreateOptions<'a> {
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
    security: Option<&'a SecurityDescriptor>,
}

impl<'a> CreateOptions<'a> {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            ..Default::default()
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

    /// The virtual size in bytes. A differencing disk has the size of its
    /// parent, and this must stay 0. A copy has the size of its source when
    /// this is 0, and can be larger.
    pub fn size(mut self, bytes: u64) -> Self {
        self.size = bytes;
        self
    }

    /// The block size in bytes; 0 picks the format's default.
    pub fn block_size(mut self, bytes: u32) -> Self {
        self.block_size = bytes;
        self
    }

    /// The logical sector size, 512 or 4096; 0 picks the default.
    pub fn sector_size(mut self, bytes: u32) -> Self {
        self.sector_size = bytes;
        self
    }

    /// The physical sector size, 512 or 4096; 0 picks the default.
    pub fn physical_sector_size(mut self, bytes: u32) -> Self {
        self.physical_sector_size = bytes;
        self
    }

    /// The disk's unique ID; a new one is generated without it.
    pub fn unique_id(mut self, id: Guid) -> Self {
        self.unique_id = Some(id);
        self
    }

    /// Makes a differencing disk over the virtual disk file `parent`.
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
    pub fn source(mut self, source: impl AsRef<Path>) -> Self {
        self.source = Some((source.as_ref().to_owned(), None));
        self
    }

    /// Fills the new disk with a copy of a source of a given storage type.
    pub fn source_with_type(mut self, source: impl AsRef<Path>, storage: StorageType) -> Self {
        self.source = Some((source.as_ref().to_owned(), Some(storage)));
        self
    }

    /// Flags for opening the parent or source.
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

    /// The address abstraction type of a persistent memory disk.
    pub fn pmem_address_abstraction(mut self, abstraction: Guid) -> Self {
        self.pmem_address_abstraction = Some(abstraction);
        self
    }

    /// The data alignment in bytes; 0 picks the default.
    pub fn data_alignment(mut self, bytes: u64) -> Self {
        self.data_alignment = bytes;
        self
    }

    /// The security descriptor of the new disk's file.
    pub fn security_descriptor(mut self, security: &'a SecurityDescriptor) -> Self {
        self.security = Some(security);
        self
    }

    /// Creates the disk and returns it open.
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
    pub fn create_async(&self) -> Result<Operation<'static, VirtualDisk>> {
        Operation::create(self.parameters()?, |parameters, overlapped, handle| {
            parameters.create(overlapped, handle)
        })
    }

    fn parameters(&self) -> Result<CreateParameters> {
        let storage = self.storage;
        let storage = storage.unwrap_or_else(|| StorageType::for_path(&self.path));
        let wide = |side: &Option<(PathBuf, Option<StorageType>)>| {
            side.as_ref().map(|(path, _)| wide_path(path)).transpose()
        };
        let side_type = |side: &Option<(PathBuf, Option<StorageType>)>| {
            let storage = side.as_ref().and_then(|(_, storage)| *storage);
            storage_type(storage.unwrap_or_default())
        };
        let mut flags = self.flags;
        let source_limit = match &self.source_limit {
            None => None,
            Some(SourceLimit::ChangesSince(id)) => {
                flags |= CreateFlags::USE_CHANGE_TRACKING_SOURCE_LIMIT;
                Some(wide_str(id)?)
            }
            Some(SourceLimit::Above(path)) => {
                flags -= CreateFlags::USE_CHANGE_TRACKING_SOURCE_LIMIT;
                Some(wide_path(path)?)
            }
        };
        let texts = [wide(&self.parent)?, wide(&self.source)?, source_limit];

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
            path: wide_path(&self.path)?,
            security: self.security.cloned(),
            flags,
            parameters,
            _texts: texts,
        })
    }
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
#[derive(Debug)]
pub struct AttachOptions<'a> {
    disk: &'a VirtualDisk,
    flags: AttachFlags,
    security: Option<&'a SecurityDescriptor>,
    range: Option<Range<u64>>,
}

impl<'a> AttachOptions<'a> {
    /// Attach flags.
    pub fn flags(mut self, flags: AttachFlags) -> Self {
        self.flags = flags;
        self
    }

    /// The security descriptor of the disk device. Without one, the device
    /// gets the file's.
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

    /// Attaches the disk. It stays attached while its handle is open, or
    /// until detached with [`AttachFlags::PERMANENT_LIFETIME`].
    pub fn attach(&self) -> Result<()> {
        let mut parameters = sys::ATTACH_VIRTUAL_DISK_PARAMETERS::default();
        let mut flags = self.flags;
        match &self.range {
            Some(range) => {
                parameters.Version = sys::ATTACH_VIRTUAL_DISK_VERSION_2;
                parameters.Anonymous.Version2.RestrictedOffset = range.start;
                parameters.Anonymous.Version2.RestrictedLength =
                    range.end.saturating_sub(range.start);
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
