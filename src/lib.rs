// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Safe, idiomatic Rust wrappers of the Windows VirtDisk API: create, open,
//! attach, merge, resize, compact, mirror and fork VHD, VHDX and VHD set
//! files, track their changes and read their metadata. On top of that, the
//! disk and volume utilities partition and format an attached disk, grow its
//! volume, and wait for or report devices as they arrive.
//!
//! ```no_run
//! # #[cfg(not(windows))] fn main() {}
//! # #[cfg(windows)]
//! # fn main() -> virtdisk_rs::Result<()> {
//! use virtdisk_rs::{Merge, VirtualDisk};
//!
//! // A 1 GiB dynamic base disk, and a differencing disk on top of it.
//! VirtualDisk::create("base.vhdx").size(1 << 30).create()?;
//! let child = VirtualDisk::create("child.vhdx").parent("base.vhdx").create()?;
//! println!("{:?}", child.size()?);
//! drop(child);
//!
//! // Merge the child back into its parent, in the background.
//! let child = VirtualDisk::open("child.vhdx").open()?;
//! let merge = child.merge_async(Merge::Range { source_depth: 1, target_depth: 2 })?;
//! println!("{:?}", merge.progress()?);
//! merge.wait()?;
//! # Ok(())
//! # }
//! ```
//!
//! The API is in `virtdisk.dll`, part of Windows. The crate builds on every
//! target so code using it can be checked anywhere; the flag and data types
//! are portable, and everything else is Windows only. Every error is an
//! [`Error`], whose code can be compared with those in [`codes`]. It often has
//! a detail, which `{error:#}` prints too.

pub mod flags;
pub mod types;

#[cfg(windows)]
mod device;
#[cfg(windows)]
mod disk;
#[cfg(windows)]
mod format;
#[cfg(windows)]
mod handle;
#[cfg(windows)]
mod info;
#[cfg(windows)]
mod ioctl;
#[cfg(windows)]
pub mod notify;
#[cfg(windows)]
mod operation;
#[cfg(windows)]
mod sys;

#[cfg(windows)]
pub use device::{
    CacheMode, Disk, FormattedVolume, GptLayout, NtfsInfo, Partition, Volume, VolumeExtent,
    all_volumes, backing_virtual_disk,
};
#[cfg(windows)]
pub use disk::{
    AttachOptions, CreateOptions, Merge, OpenOptions, RawScsi, ScsiResponse, VirtualDisk,
    attached_virtual_disks,
};
pub use flags::{
    AccessMask, ApplySnapshotFlags, AttachFlags, CompactFlags, CreateFlags, DeleteSnapshotFlags,
    DependencyFlags, DependencyQuery, DiskAttributes, ExpandFlags, ForkFlags, MirrorFlags,
    ModifyVhdSetFlags, OpenFlags, PartitionAttributes, ResizeFlags, TakeSnapshotFlags,
};
#[cfg(windows)]
pub use format::{FormatOptions, format_volume};
#[cfg(windows)]
pub use handle::{Borrowed, BorrowedDisk, BorrowedVirtualDisk, BorrowedVolume};
#[cfg(windows)]
pub use info::storage_dependencies;
#[cfg(windows)]
pub use operation::Operation;
pub use types::{
    ChangeTracking, DiskFormat, DiskSize, ParentLocation, PhysicalDisk, Progress, ProviderSubtype,
    StorageDependency, StorageType, VENDOR_MICROSOFT,
};
pub use winerror_rs::{Error, HResult, Result, codes};
pub use winutils_rs::guid::Guid;
#[cfg(windows)]
pub use winutils_rs::security::SecurityDescriptor;
