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
        /// Operations on the whole disk, such as compact, merge and expand.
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
        /// Open only the given file, not its parents, for example to repair a
        /// link to a parent.
        const NO_PARENTS = 0x1;
        /// The file is empty: don't check that it holds a virtual disk.
        const BLANK_FILE = 0x2;
        /// Load the disk that the system boots from. Only for the kernel, at
        /// boot time.
        const BOOT_DRIVE = 0x4;
        /// Open the file through the host's cache.
        const CACHED_IO = 0x8;
        /// Open only the given file, and then its parents one at a time with
        /// [`VirtualDisk::add_parent`](crate::VirtualDisk::add_parent). This
        /// leaves the paths of the parents in the file as they are. It needs
        /// [`OpenOptions::read_only`](crate::OpenOptions::read_only).
        const CUSTOM_DIFF_CHAIN = 0x10;
        /// Open the parents, but not the disk itself, through the host's cache.
        const PARENT_CACHED_IO = 0x20;
        /// Open only the VHD set file, without its virtual disks.
        const VHDSET_FILE_ONLY = 0x40;
        /// Don't look for a parent at its path relative to the child. Not for VHD
        /// sets, which know their files only by such paths.
        const IGNORE_RELATIVE_PARENT_LOCATOR = 0x80;
        /// Don't flush writes to the file, neither of data nor of metadata. A
        /// crash of the host can then damage the disk. Windows Server 2022 and
        /// 2025 refuse this with `E_INVALIDARG`, whatever the disk and the other
        /// options are.
        const NO_WRITE_HARDENING = 0x100;
        /// Open the file even if NTFS compresses it. Otherwise that is an error,
        /// except with [`OpenOptions::info_only`](crate::OpenOptions::info_only).
        const SUPPORT_COMPRESSED_VOLUMES = 0x200;
        /// Open the file even if it is sparse, on any file system. Otherwise that
        /// is an error on NTFS, except with
        /// [`OpenOptions::info_only`](crate::OpenOptions::info_only).
        const SUPPORT_SPARSE_FILES_ANY_FS = 0x400;
        /// Open the file even if it is encrypted (EFS). Otherwise that is an error,
        /// except with [`OpenOptions::info_only`](crate::OpenOptions::info_only).
        /// Windows Server 2022 doesn't know this flag.
        const SUPPORT_ENCRYPTED_FILES = 0x800;
    }

    /// Options for creating a virtual disk (`CREATE_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CreateFlags: u32 {
        /// Allocate the whole file up front: a fixed size disk.
        const FULL_PHYSICAL_ALLOCATION = 0x1;
        /// Take ownership of a source that is a physical disk, so that nothing
        /// changes it during the copy. The disk must be offline or read-only
        /// already. It doesn't do anything for sources that are files.
        const PREVENT_WRITES_TO_SOURCE_DISK = 0x2;
        /// Don't copy the parent's metadata and the state of its blocks into a
        /// differencing disk: the parent is only a stand-in for the real one,
        /// which is set later.
        const DO_NOT_COPY_METADATA_FROM_PARENT = 0x4;
        /// Also create the disk that a VHD set keeps its data in. A new set always
        /// gets this flag, unless it has
        /// [`VHD_SET_USE_ORIGINAL_BACKING_STORAGE`](Self::VHD_SET_USE_ORIGINAL_BACKING_STORAGE):
        /// without either, Windows writes past the end of its memory.
        const CREATE_BACKING_STORAGE = 0x8;
        /// The limit of the source is a change tracking ID.
        /// [`CreateOptions::source_changes_since`](crate::CreateOptions::source_changes_since)
        /// sets it.
        const USE_CHANGE_TRACKING_SOURCE_LIMIT = 0x10;
        /// If the parent tracks its changes, so does the new differencing
        /// disk, which then also knows the parent's change tracking IDs.
        const PRESERVE_PARENT_CHANGE_TRACKING_STATE = 0x20;
        /// Move the source's file into the new VHD set instead of copying it. It
        /// gets another name. Not together with
        /// [`CREATE_BACKING_STORAGE`](Self::CREATE_BACKING_STORAGE).
        const VHD_SET_USE_ORIGINAL_BACKING_STORAGE = 0x40;
        /// Create the disk as a sparse file. On NTFS, this takes
        /// [`SUPPORT_SPARSE_FILES_ANY_FS`](Self::SUPPORT_SPARSE_FILES_ANY_FS) too,
        /// and [`OpenFlags::SUPPORT_SPARSE_FILES_ANY_FS`] to open the disk again.
        ///
        /// It saves room for a fixed VHD file, which then only takes up what was
        /// written to it. A fixed VHDX file is written in full all the same.
        const SPARSE_FILE = 0x80;
        /// Create a disk that can be the storage of a virtual persistent memory
        /// device. It has to be a VHDX file, and a fixed one
        /// ([`FULL_PHYSICAL_ALLOCATION`](Self::FULL_PHYSICAL_ALLOCATION)). Its
        /// sectors have 4096 bytes.
        const PMEM_COMPATIBLE = 0x100;
        /// Leave the file compressed in a folder whose new files NTFS compresses.
        /// Without this, the file isn't. Opening it again takes
        /// [`OpenFlags::SUPPORT_COMPRESSED_VOLUMES`].
        const SUPPORT_COMPRESSED_VOLUMES = 0x200;
        /// Use [`SPARSE_FILE`](Self::SPARSE_FILE) on any file system. It doesn't
        /// work on its own.
        const SUPPORT_SPARSE_FILES_ANY_FS = 0x400;
    }

    /// Options for attaching a virtual disk (`ATTACH_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AttachFlags: u32 {
        /// Attach read-only. ISO files need it.
        const READ_ONLY = 0x1;
        /// Don't assign drive letters to the disk's volumes.
        const NO_DRIVE_LETTER = 0x2;
        /// Keep the disk attached after its handles are closed, until it is
        /// detached or the host restarts.
        const PERMANENT_LIFETIME = 0x4;
        /// The disk isn't for this host but for a virtual machine. So it has no
        /// [`physical_path`](crate::VirtualDisk::physical_path).
        const NO_LOCAL_HOST = 0x8;
        /// Give the volumes the security descriptor that Windows gives to
        /// others, not the one of the disk's file. One that is set with
        /// [`security_descriptor`](crate::AttachOptions::security_descriptor)
        /// counts all the same.
        const NO_SECURITY_DESCRIPTOR = 0x10;
        /// Don't apply the host's encryption policy for new volumes to the
        /// disk.
        const BYPASS_DEFAULT_ENCRYPTION_POLICY = 0x20;
        /// Attach the disk without Plug and Play, as a device such as
        /// `\\.\VhdHardDisk{..}`. It isn't one of the host's disks: Windows
        /// doesn't look for partitions on it, and gives it no number.
        ///
        /// With only one partition attached, such as with
        /// [`SINGLE_PARTITION`](Self::SINGLE_PARTITION), the device is a
        /// volume: `\\.\VhdHardDisk{..}\file.txt` is a file on it.
        const NON_PNP = 0x40;
        /// Attach only the range given to
        /// [`AttachOptions::restricted_range`](crate::AttachOptions::restricted_range),
        /// which sets it. It needs [`NON_PNP`](Self::NON_PNP).
        const RESTRICTED_RANGE = 0x80;
        /// Attach only the disk's data partition, of which there must be one.
        /// It needs [`NON_PNP`](Self::NON_PNP).
        const SINGLE_PARTITION = 0x100;
        /// Also make the device a volume with a path such as
        /// `\\?\Volume{..}\`, which [`all_volumes`](crate::all_volumes) finds
        /// and which can be mounted in a folder. It needs
        /// [`NON_PNP`](Self::NON_PNP).
        const REGISTER_VOLUME = 0x200;
        /// Attach the disk again each time the host boots, until it is detached.
        /// It needs [`PERMANENT_LIFETIME`](Self::PERMANENT_LIFETIME), and a
        /// Windows that is newer than Windows Server 2022.
        const AT_BOOT = 0x400;
    }

    /// Options for compacting a virtual disk (`COMPACT_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CompactFlags: u32 {
        /// Skip the scan for zeroed blocks.
        const NO_ZERO_SCAN = 0x1;
        /// Don't move blocks. Then only those at the end of the file are given
        /// back.
        const NO_BLOCK_MOVES = 0x2;
    }

    /// Options for expanding a virtual disk (`EXPAND_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ExpandFlags: u32 {
        /// Tell the users of the disk about its new size. Microsoft's
        /// documentation doesn't have this flag.
        const NOTIFY_CHANGE = 0x1;
    }

    /// Options for mirroring a virtual disk (`MIRROR_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct MirrorFlags: u32 {
        /// Mirror into an existing virtual disk, which is overwritten. Without this,
        /// there must be no file yet.
        const EXISTING_FILE = 0x1;
        /// Leave the mirror inactive. Microsoft's documentation has the flag,
        /// but not what it does.
        const SKIP_MIRROR_ACTIVATION = 0x2;
        /// Compress SMB traffic to the mirror.
        const ENABLE_SMB_COMPRESSION = 0x4;
        /// The mirror is part of a live migration.
        const IS_LIVE_MIGRATION = 0x8;
    }

    /// Options for forking a virtual disk (`FORK_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ForkFlags: u32 {
        /// Copy into an existing virtual disk, which is overwritten. Without this,
        /// there must be no file yet.
        const EXISTING_FILE = 0x1;
    }

    /// Options for resizing a virtual disk (`RESIZE_VIRTUAL_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ResizeFlags: u32 {
        /// Don't check that the disk's partitions still fit. Shrinking the disk
        /// can then destroy their data.
        const ALLOW_UNSAFE_VIRTUAL_SIZE = 0x1;
        /// Shrink as far as the disk's partitions allow. The new size must be 0.
        const RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE = 0x2;
    }

    /// Options for taking a snapshot of a VHD set
    /// (`TAKE_SNAPSHOT_VHDSET_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct TakeSnapshotFlags: u32 {
        /// Take a snapshot that can be written to.
        const WRITEABLE = 0x1;
    }

    /// Options for deleting a snapshot of a VHD set
    /// (`DELETE_SNAPSHOT_VHDSET_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DeleteSnapshotFlags: u32 {
        /// Leave a reference point behind, so that the changes since the
        /// snapshot can still be queried. It needs
        /// [change tracking](crate::VirtualDisk::set_change_tracking) to be on.
        const PERSIST_RCT = 0x1;
    }

    /// Options for going back to a snapshot of a VHD set
    /// (`APPLY_SNAPSHOT_VHDSET_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ApplySnapshotFlags: u32 {
        /// The snapshot is one that can be written to.
        const WRITEABLE = 0x1;
    }

    /// Options for changing what a VHD set records about a snapshot
    /// (`MODIFY_VHDSET_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ModifyVhdSetFlags: u32 {
        /// The snapshot is one that can be written to.
        const WRITEABLE_SNAPSHOT = 0x1;
    }

    /// What [`storage_dependencies`](crate::storage_dependencies) reports
    /// (`GET_STORAGE_DEPENDENCY_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DependencyQuery: u32 {
        /// Report the virtual disks that the volume or disk is on. Without it,
        /// the report is about the ones whose files are on the volume or disk.
        const HOST_VOLUMES = 0x1;
        /// The handle is to a disk, not to a volume or a folder.
        const DISK_HANDLE = 0x2;
    }

    /// What kind of virtual disk a storage dependency is
    /// (`DEPENDENT_DISK_FLAG`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DependencyFlags: u32 {
        /// Several files make up the disk.
        const MULT_BACKING_FILES = 0x1;
        /// The file has room for the whole disk: a fixed one.
        const FULLY_ALLOCATED = 0x2;
        /// Read-only.
        const READ_ONLY = 0x4;
        /// The file is on another machine.
        const REMOTE = 0x8;
        /// The volume on the disk is the system volume.
        const SYSTEM_VOLUME = 0x10;
        /// The file is on the system volume.
        const SYSTEM_VOLUME_PARENT = 0x20;
        /// The file is on a removable disk.
        const REMOVABLE = 0x40;
        /// The volumes on the disk get no drive letters.
        const NO_DRIVE_LETTER = 0x80;
        /// A parent in a differencing chain.
        const PARENT = 0x100;
        /// Attached to something else than this host, such as a virtual machine.
        const NO_HOST_DISK = 0x200;
        /// Stays attached after its handles are closed.
        const PERMANENT_LIFETIME = 0x400;
        /// The file can be on a compressed volume.
        const SUPPORT_COMPRESSED_VOLUMES = 0x800;
        /// The file can be sparse, on any file system.
        const ALWAYS_ALLOW_SPARSE = 0x1000;
        /// The file can be encrypted.
        const SUPPORT_ENCRYPTED_FILES = 0x2000;
    }

    /// What Windows does with a disk ([`Disk::attributes`](crate::Disk::attributes)).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DiskAttributes: u64 {
        /// The disk is offline: its volumes don't show up.
        const OFFLINE = 0x1;
        /// The disk can't be written to.
        const READ_ONLY = 0x2;
    }

    /// The attributes of a partition of a GPT disk. The ones from
    /// [`DAX`](Self::DAX) on are for
    /// [basic data partitions](crate::Partition::BASIC_DATA).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct PartitionAttributes: u64 {
        /// The computer needs the partition to work: disk tools leave it alone.
        const PLATFORM_REQUIRED = 0x1;
        /// The firmware doesn't look for a file system on the partition.
        const NO_BLOCK_IO_PROTOCOL = 0x2;
        /// A legacy BIOS can boot from the partition.
        const LEGACY_BIOS_BOOTABLE = 0x4;
        /// The volume uses direct access to persistent memory.
        const DAX = 1 << 58;
        /// The volume is offline.
        const OFFLINE = 1 << 59;
        /// The volume can't be written to.
        const READ_ONLY = 1 << 60;
        /// The volume is a shadow copy of another one.
        const SHADOW_COPY = 1 << 61;
        /// The volume doesn't show up.
        const HIDDEN = 1 << 62;
        /// The volume gets no drive letter by itself.
        const NO_DRIVE_LETTER = 1 << 63;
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
