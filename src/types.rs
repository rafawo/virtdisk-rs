// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Plain data types the VirtDisk functions take and return.

use std::path::{Path, PathBuf};

use winutils_rs::guid::Guid;

use crate::flags::DependencyFlags;

/// The vendor ID of every disk format Windows provides.
pub const VENDOR_MICROSOFT: Guid = Guid::from_u128(0xec984aec_a0f9_47e9_901f_71415a66345b);

/// A virtual disk file format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DiskFormat {
    /// The one of the file's extension. Windows doesn't look at the contents.
    Detect,
    /// An ISO image, read-only.
    Iso,
    /// A VHD file.
    Vhd,
    /// A VHDX file.
    Vhdx,
    /// A VHD set, which tracks VHDX snapshots for shared disks. Its file has to
    /// have the extension `.vhds`.
    VhdSet,
    /// A format this crate doesn't know, by its device ID.
    Other(u32),
}

impl DiskFormat {
    /// The format a file's extension stands for: `.iso`, `.vhd`, `.vhdx` or
    /// `.vhds`, in any case. Anything else is [`DiskFormat::Detect`].
    pub fn from_extension(path: &Path) -> Self {
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        match extension.to_ascii_lowercase().as_str() {
            "iso" => DiskFormat::Iso,
            "vhd" => DiskFormat::Vhd,
            "vhdx" => DiskFormat::Vhdx,
            "vhds" => DiskFormat::VhdSet,
            _ => DiskFormat::Detect,
        }
    }

    /// The API's device ID for the format.
    pub const fn device_id(self) -> u32 {
        match self {
            DiskFormat::Detect => 0,
            DiskFormat::Iso => 1,
            DiskFormat::Vhd => 2,
            DiskFormat::Vhdx => 3,
            DiskFormat::VhdSet => 4,
            DiskFormat::Other(id) => id,
        }
    }

    /// The format for an API device ID.
    pub const fn from_device_id(id: u32) -> Self {
        match id {
            0 => DiskFormat::Detect,
            1 => DiskFormat::Iso,
            2 => DiskFormat::Vhd,
            3 => DiskFormat::Vhdx,
            4 => DiskFormat::VhdSet,
            other => DiskFormat::Other(other),
        }
    }
}

/// A virtual storage type: a format and the vendor that provides it
/// (`VIRTUAL_STORAGE_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StorageType {
    /// The file format.
    pub format: DiskFormat,
    /// The vendor: [`VENDOR_MICROSOFT`] for the formats in Windows. With any
    /// other one, or nil, Windows goes by the file's extension, whatever
    /// [`format`](Self::format) says.
    pub vendor: Guid,
}

impl StorageType {
    /// The type that the file's extension stands for.
    pub const DETECT: StorageType = StorageType {
        format: DiskFormat::Detect,
        vendor: Guid::NIL,
    };

    /// A format provided by Windows.
    pub const fn microsoft(format: DiskFormat) -> Self {
        Self {
            format,
            vendor: VENDOR_MICROSOFT,
        }
    }

    /// The storage type for a path's extension, or [`StorageType::DETECT`].
    pub fn for_path(path: &Path) -> Self {
        match DiskFormat::from_extension(path) {
            DiskFormat::Detect => Self::DETECT,
            format => Self::microsoft(format),
        }
    }
}

impl Default for StorageType {
    fn default() -> Self {
        Self::DETECT
    }
}

/// How a virtual disk stores its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProviderSubtype {
    /// The file is allocated in full.
    Fixed,
    /// The file grows as data is written.
    Dynamic,
    /// The file holds changes over a parent disk.
    Differencing,
    /// A value this crate doesn't know.
    Other(u32),
}

impl ProviderSubtype {
    /// The subtype for its API value.
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            2 => ProviderSubtype::Fixed,
            3 => ProviderSubtype::Dynamic,
            4 => ProviderSubtype::Differencing,
            other => ProviderSubtype::Other(other),
        }
    }
}

/// The sizes of a virtual disk, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DiskSize {
    /// The size the guest or host sees.
    pub virtual_size: u64,
    /// The size of the file.
    pub physical_size: u64,
    /// The block size, or 0 for a fixed disk.
    pub block_size: u32,
    /// The logical sector size.
    pub sector_size: u32,
}

/// The sector layout of the disk a virtual disk's file is on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct PhysicalDisk {
    /// Logical sector size in bytes.
    pub logical_sector_size: u32,
    /// Physical sector size in bytes.
    pub physical_sector_size: u32,
    /// Whether the file is on a remote file system.
    pub is_remote: bool,
}

/// Where a differencing disk's parent is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ParentLocation {
    /// Whether the parent was found. If so, `paths` holds its one path;
    /// otherwise every path the disk tried.
    pub resolved: bool,
    /// The parent's path, or the paths that were tried.
    pub paths: Vec<PathBuf>,
}

/// The resilient change tracking (RCT) state of a virtual disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ChangeTracking {
    /// Whether change tracking is on.
    pub enabled: bool,
    /// Whether there are changes newer than `most_recent_id`.
    pub newer_changes: bool,
    /// The most recent change tracking ID, for
    /// [`VirtualDisk::query_changes`](crate::VirtualDisk::query_changes).
    pub most_recent_id: String,
}

/// A virtual disk that a volume or disk is on, or whose file is on it, as
/// [`storage_dependencies`](crate::storage_dependencies) reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct StorageDependency {
    /// What kind of virtual disk it is.
    pub flags: DependencyFlags,
    /// Provider specific flags.
    pub provider_flags: u32,
    /// The virtual disk's storage type.
    pub storage_type: StorageType,
    /// Where in its differencing chain the virtual disk is: 0 for the disk at
    /// the bottom, which has no parent, and the most for the one that is
    /// attached. The others have [`DependencyFlags::PARENT`].
    pub ancestor_level: u32,
    /// The device that the virtual disk is attached as, such as
    /// `\\.\PhysicalDrive2`.
    pub device_name: PathBuf,
    /// The volume that the virtual disk's file is on, as `\\?\Volume{..}\`.
    /// Empty if Windows only knows the file's path on a share.
    pub host_volume_name: PathBuf,
    /// The volume on the virtual disk, as `\\?\Volume{..}\`. Empty if the
    /// question wasn't about one.
    pub dependent_volume_name: PathBuf,
    /// The virtual disk's file on `host_volume_name`, such as
    /// `\disks\data.vhdx`, or its whole path on a share.
    pub dependent_volume_relative_path: PathBuf,
}

/// The progress of an asynchronous operation (`VIRTUAL_DISK_PROGRESS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Progress {
    /// `ERROR_IO_PENDING` (997) while the operation runs, and then its result: 0
    /// for success, or another Win32 error code.
    pub status: u32,
    /// How far the operation is, while it runs.
    pub current: u64,
    /// The value that `current` has once all the work is done. Before the
    /// operation knows it, this is 0.
    pub total: u64,
}

/// The status of an operation that runs.
const ERROR_IO_PENDING: u32 = 997;

impl Progress {
    /// The progress as a fraction from 0 to 1, or `None` if the operation
    /// doesn't know its total yet, or failed. It can go back a little.
    pub fn fraction(&self) -> Option<f64> {
        match self.status {
            0 => Some(1.0),
            ERROR_IO_PENDING if self.total != 0 => Some(self.current as f64 / self.total as f64),
            _ => None,
        }
    }

    /// Whether all the work is done. An operation can go on after that: a mirror
    /// and a fork write to both files until they're told to switch to the copy.
    pub fn is_complete(&self) -> bool {
        match self.status {
            ERROR_IO_PENDING => self.total != 0 && self.current == self.total,
            status => status == 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_from_extensions() {
        assert_eq!(
            DiskFormat::from_extension(Path::new("a.VHDX")),
            DiskFormat::Vhdx
        );
        assert_eq!(
            DiskFormat::from_extension(Path::new("a.vhd")),
            DiskFormat::Vhd
        );
        assert_eq!(
            DiskFormat::from_extension(Path::new("a.iso")),
            DiskFormat::Iso
        );
        assert_eq!(
            DiskFormat::from_extension(Path::new("a.vhds")),
            DiskFormat::VhdSet
        );
        assert_eq!(
            DiskFormat::from_extension(Path::new("a.img")),
            DiskFormat::Detect
        );
        assert_eq!(StorageType::for_path(Path::new("a")), StorageType::DETECT);
        assert_eq!(
            StorageType::for_path(Path::new("a.vhdx")),
            StorageType {
                format: DiskFormat::Vhdx,
                vendor: VENDOR_MICROSOFT
            }
        );
        for id in 0..6 {
            assert_eq!(DiskFormat::from_device_id(id).device_id(), id);
        }
    }

    #[test]
    fn progress_of_an_operation() {
        let of = |status, current, total| {
            let progress = Progress {
                status,
                current,
                total,
            };
            (progress.fraction(), progress.is_complete())
        };
        assert_eq!(of(997, 0, 0), (None, false));
        assert_eq!(of(997, 1, 4), (Some(0.25), false));
        assert_eq!(of(997, 4, 4), (Some(1.0), true));
        assert_eq!(of(0, 0, 0), (Some(1.0), true));
        // ERROR_DISK_FULL
        assert_eq!(of(112, 4, 4), (None, false));
    }
}
