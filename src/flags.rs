// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Flags the VirtDisk functions take, as [`mod@bitflags`] types.
//!
//! The values are the SDK's, so `bits()` gives what the Win32 function
//! expects. Each type documents the function it belongs to.

use bitflags::bitflags;

bitflags! {
    /// What a handle opened with version 1 parameters may do
    /// (`VIRTUAL_DISK_ACCESS_MASK`). Handles opened with the newer parameter
    /// versions ignore it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AccessMask: u32 {
        /// Attach read-only.
        const ATTACH_RO = 0x0001_0000;
        /// Attach read-write.
        const ATTACH_RW = 0x0002_0000;
        /// Detach.
        const DETACH = 0x0004_0000;
        /// Get information.
        const GET_INFO = 0x0008_0000;
        /// Create.
        const CREATE = 0x0010_0000;
        /// Metadata operations such as compact, merge and expand.
        const METAOPS = 0x0020_0000;
        /// Read: attach read-only, detach and get information.
        const READ = 0x000d_0000;
        /// Everything.
        const ALL = 0x003f_0000;
        /// Write: attach read-write, create and metadata operations.
        const WRITABLE = 0x0032_0000;
    }

    /// Options for opening a virtual disk (`OPEN_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct OpenFlags: u32 {
        /// Open only the given file, not its parents.
        const NO_PARENTS = 0x1;
        /// Open an empty file as a blank disk.
        const BLANK_FILE = 0x2;
        /// Open a disk that is the boot drive.
        const BOOT_DRIVE = 0x4;
        /// Use the host's cache for the disk.
        const CACHED_IO = 0x8;
        /// Open a differencing chain one parent at a time with
        /// [`VirtualDisk::add_parent`](crate::VirtualDisk::add_parent).
        const CUSTOM_DIFF_CHAIN = 0x10;
        /// Use the host's cache for the parents.
        const PARENT_CACHED_IO = 0x20;
        /// Open only the VHD set file, not its backing files.
        const VHDSET_FILE_ONLY = 0x40;
        /// Ignore the relative parent locator.
        const IGNORE_RELATIVE_PARENT_LOCATOR = 0x80;
        /// Skip write hardening.
        const NO_WRITE_HARDENING = 0x100;
        /// Allow the file to be on a compressed volume.
        const SUPPORT_COMPRESSED_VOLUMES = 0x200;
        /// Allow sparse files on any file system.
        const SUPPORT_SPARSE_FILES_ANY_FS = 0x400;
        /// Allow the file to be encrypted.
        const SUPPORT_ENCRYPTED_FILES = 0x800;
    }

    /// Options for creating a virtual disk (`CREATE_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CreateFlags: u32 {
        /// Allocate the whole file up front: a fixed size disk.
        const FULL_PHYSICAL_ALLOCATION = 0x1;
        /// Take a snapshot of the source disk and copy from it, so writes to
        /// the source are blocked while the copy runs.
        const PREVENT_WRITES_TO_SOURCE_DISK = 0x2;
        /// Don't copy the parent's metadata into a differencing disk.
        const DO_NOT_COPY_METADATA_FROM_PARENT = 0x4;
        /// Create the backing storage of a VHD set as well.
        const CREATE_BACKING_STORAGE = 0x8;
        /// Copy only the changes since the source limit's change tracking ID.
        const USE_CHANGE_TRACKING_SOURCE_LIMIT = 0x10;
        /// Keep the parent's change tracking state.
        const PRESERVE_PARENT_CHANGE_TRACKING_STATE = 0x20;
        /// Use the original backing storage of a VHD set.
        const VHD_SET_USE_ORIGINAL_BACKING_STORAGE = 0x40;
        /// Create the file sparse.
        const SPARSE_FILE = 0x80;
        /// Make the disk compatible with persistent memory.
        const PMEM_COMPATIBLE = 0x100;
        /// Allow the file to be on a compressed volume.
        const SUPPORT_COMPRESSED_VOLUMES = 0x200;
        /// Allow sparse files on any file system.
        const SUPPORT_SPARSE_FILES_ANY_FS = 0x400;
    }

    /// Options for attaching a virtual disk (`ATTACH_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AttachFlags: u32 {
        /// Attach read-only.
        const READ_ONLY = 0x1;
        /// Don't assign drive letters to the disk's volumes.
        const NO_DRIVE_LETTER = 0x2;
        /// Keep the disk attached after the handle closes, until it is
        /// detached or the host restarts.
        const PERMANENT_LIFETIME = 0x4;
        /// Don't attach to the local host, only make the disk available.
        const NO_LOCAL_HOST = 0x8;
        /// Ignore the security descriptor.
        const NO_SECURITY_DESCRIPTOR = 0x10;
        /// Bypass the default encryption policy.
        const BYPASS_DEFAULT_ENCRYPTION_POLICY = 0x20;
        /// Attach without Plug and Play.
        const NON_PNP = 0x40;
        /// Attach only the range given to
        /// [`AttachOptions::restricted_range`](crate::AttachOptions::restricted_range).
        const RESTRICTED_RANGE = 0x80;
        /// Attach a single partition.
        const SINGLE_PARTITION = 0x100;
        /// Register the volume.
        const REGISTER_VOLUME = 0x200;
        /// Attach again when the host boots.
        const AT_BOOT = 0x400;
    }

    /// Options for compacting a virtual disk (`COMPACT_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CompactFlags: u32 {
        /// Skip the scan for zeroed blocks.
        const NO_ZERO_SCAN = 0x1;
        /// Don't move blocks.
        const NO_BLOCK_MOVES = 0x2;
    }

    /// Options for mirroring a virtual disk (`MIRROR_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MirrorFlags: u32 {
        /// Mirror into an existing file.
        const EXISTING_FILE = 0x1;
        /// Don't switch to the mirror when it is in sync.
        const SKIP_MIRROR_ACTIVATION = 0x2;
        /// Compress SMB traffic to the mirror.
        const ENABLE_SMB_COMPRESSION = 0x4;
        /// The mirror is part of a live migration.
        const IS_LIVE_MIGRATION = 0x8;
    }

    /// Options for resizing a virtual disk (`RESIZE_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ResizeFlags: u32 {
        /// Allow shrinking below the end of the last partition.
        const ALLOW_UNSAFE_VIRTUAL_SIZE = 0x1;
        /// Shrink to the smallest safe size; the new size is ignored.
        const RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE = 0x2;
    }

    /// What [`storage_dependencies`](crate::storage_dependencies) reports
    /// (`GET_STORAGE_DEPENDENCY_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DependencyQuery: u32 {
        /// Report the volumes the dependencies' files are on as well.
        const HOST_VOLUMES = 0x1;
        /// The handle is to a disk, not to a volume or a file.
        const DISK_HANDLE = 0x2;
    }

    /// What a storage dependency is (`DEPENDENT_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DependencyFlags: u32 {
        /// Several backing files make up the disk.
        const MULT_BACKING_FILES = 0x1;
        /// Fully allocated.
        const FULLY_ALLOCATED = 0x2;
        /// Read-only.
        const READ_ONLY = 0x4;
        /// On a remote file system.
        const REMOTE = 0x8;
        /// Holds the system volume.
        const SYSTEM_VOLUME = 0x10;
        /// Its parent holds the system volume.
        const SYSTEM_VOLUME_PARENT = 0x20;
        /// On removable media.
        const REMOVABLE = 0x40;
        /// Volumes get no drive letter.
        const NO_DRIVE_LETTER = 0x80;
        /// A parent of a differencing disk.
        const PARENT = 0x100;
        /// Not on a host disk.
        const NO_HOST_DISK = 0x200;
        /// Stays attached after its handle closes.
        const PERMANENT_LIFETIME = 0x400;
        /// On a compressed volume.
        const SUPPORT_COMPRESSED_VOLUMES = 0x800;
        /// Always allows sparse files.
        const ALWAYS_ALLOW_SPARSE = 0x1000;
        /// Encrypted files are allowed.
        const SUPPORT_ENCRYPTED_FILES = 0x2000;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_masks_match_the_sdk() {
        assert_eq!(
            AccessMask::READ,
            AccessMask::ATTACH_RO | AccessMask::DETACH | AccessMask::GET_INFO
        );
        assert_eq!(
            AccessMask::WRITABLE,
            AccessMask::ATTACH_RW | AccessMask::CREATE | AccessMask::METAOPS
        );
        assert_eq!(AccessMask::ALL.bits(), 0x003f_0000);
    }
}
