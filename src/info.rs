// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Information, metadata, storage dependencies and VHD set snapshots.

use core::mem::offset_of;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::path::{Component, Path, PathBuf};

use windows_sys::Win32::Storage::Vhd as sys;
use winerror_rs::{Error, Result, codes};
use winutils_rs::guid::Guid;
use winutils_rs::wide;

use crate::disk::VirtualDisk;
use crate::flags::{
    ApplySnapshotFlags, DeleteSnapshotFlags, DependencyFlags, DependencyQuery, ModifyVhdSetFlags,
    TakeSnapshotFlags,
};
use crate::sys::{
    aligned_buffer, check, from_guid, from_storage_type, guid, split_wide, too_small, wide_path,
};
use crate::types::{
    ChangeTracking, DiskSize, ParentLocation, PhysicalDisk, ProviderSubtype, StorageDependency,
    StorageType,
};

/// A buffer with a `GET_VIRTUAL_DISK_INFO` that the API filled, and zeros after
/// it.
struct Info(Vec<u64>);

impl Info {
    fn get(&self) -> &sys::GET_VIRTUAL_DISK_INFO {
        // SAFETY: the buffer is 8-byte aligned and at least the size of the
        // structure, and the API filled it.
        unsafe { &*self.0.as_ptr().cast() }
    }

    /// The UTF-16 units from the byte `offset`, where a field of variable size
    /// starts, to the end of the buffer. The size that the API reports can't
    /// say where the field ends: it leaves out most of a change tracking ID.
    fn tail(&self, offset: usize) -> &[u16] {
        // SAFETY: every bit pattern is a `u16`, and the slice is exactly the
        // buffer.
        let text = unsafe { core::slice::from_raw_parts(self.0.as_ptr().cast(), self.0.len() * 4) };
        &text[offset / 2..]
    }
}

/// Reads a `BOOL` field.
fn flag(value: windows_sys::core::BOOL) -> bool {
    value != 0
}

impl VirtualDisk {
    fn info(&self, version: sys::GET_VIRTUAL_DISK_INFO_VERSION) -> Result<Info> {
        // More than any change tracking ID needs: the API cuts one that
        // doesn't fit instead of failing. Paths that don't fit are an error.
        let mut bytes = 4096;
        loop {
            let mut buffer = aligned_buffer(bytes);
            // SAFETY: the buffer is aligned and large enough for the header.
            unsafe {
                (*buffer.as_mut_ptr().cast::<sys::GET_VIRTUAL_DISK_INFO>()).Version = version
            };
            let mut size = (buffer.len() * 8) as u32;
            // SAFETY: the buffer is writable for `size` bytes.
            let code = unsafe {
                sys::GetVirtualDiskInformation(
                    self.raw(),
                    &mut size,
                    buffer.as_mut_ptr().cast(),
                    core::ptr::null_mut(),
                )
            };
            if too_small(code) && size as usize > buffer.len() * 8 {
                bytes = size as usize;
                continue;
            }
            check(code)?;
            return Ok(Info(buffer));
        }
    }

    /// The disk's virtual and physical sizes, block size and sector size.
    pub fn size(&self) -> Result<DiskSize> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_SIZE)?;
        // SAFETY: the API filled the field this version asks for.
        let size = unsafe { info.get().Anonymous.Size };
        Ok(DiskSize {
            virtual_size: size.VirtualSize,
            physical_size: size.PhysicalSize,
            block_size: size.BlockSize,
            sector_size: size.SectorSize,
        })
    }

    /// The ID of a VHD. For a VHDX, this is the ID of the data that it has now,
    /// which changes when the disk is written to, and which the differencing
    /// disks over it record as their
    /// [`parent_identifier`](Self::parent_identifier). Use
    /// [`virtual_disk_id`](Self::virtual_disk_id) to recognize a VHDX.
    pub fn identifier(&self) -> Result<Guid> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_IDENTIFIER)?;
        // SAFETY: as in `size`.
        Ok(from_guid(unsafe { info.get().Anonymous.Identifier }))
    }

    /// Where a differencing disk's parent is.
    pub fn parent_location(&self) -> Result<ParentLocation> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_PARENT_LOCATION)?;
        // SAFETY: as in `size`.
        let location = unsafe { &info.get().Anonymous.ParentLocation };
        let paths = info.tail(offset_of!(
            sys::GET_VIRTUAL_DISK_INFO,
            Anonymous.ParentLocation.ParentLocationBuffer
        ));
        Ok(ParentLocation {
            resolved: flag(location.ParentResolved),
            paths: split_wide(paths)
                .map(|path| PathBuf::from(wide::os_from_wide(path)))
                .collect(),
        })
    }

    /// The [`identifier`](Self::identifier) that a differencing disk's parent
    /// had when the disk was created.
    pub fn parent_identifier(&self) -> Result<Guid> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_PARENT_IDENTIFIER)?;
        // SAFETY: as in `size`.
        Ok(from_guid(unsafe { info.get().Anonymous.ParentIdentifier }))
    }

    /// The parent's timestamp that a differencing disk recorded.
    pub fn parent_timestamp(&self) -> Result<u32> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_PARENT_TIMESTAMP)?;
        // SAFETY: as in `size`.
        Ok(unsafe { info.get().Anonymous.ParentTimestamp })
    }

    /// The disk's storage type.
    pub fn storage_type(&self) -> Result<StorageType> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_VIRTUAL_STORAGE_TYPE)?;
        // SAFETY: as in `size`.
        Ok(from_storage_type(unsafe {
            info.get().Anonymous.VirtualStorageType
        }))
    }

    /// Whether the disk is fixed, dynamic or differencing.
    pub fn provider_subtype(&self) -> Result<ProviderSubtype> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE)?;
        // SAFETY: as in `size`.
        Ok(ProviderSubtype::from_raw(unsafe {
            info.get().Anonymous.ProviderSubtype
        }))
    }

    /// Whether the disk is aligned to 4 KiB.
    pub fn is_4k_aligned(&self) -> Result<bool> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_IS_4K_ALIGNED)?;
        // SAFETY: as in `size`.
        Ok(flag(unsafe { info.get().Anonymous.Is4kAligned }))
    }

    /// Whether the disk is attached and in use.
    pub fn is_loaded(&self) -> Result<bool> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_IS_LOADED)?;
        // SAFETY: as in `size`.
        Ok(flag(unsafe { info.get().Anonymous.IsLoaded }))
    }

    /// The sector layout of the disk the file is on.
    pub fn physical_disk(&self) -> Result<PhysicalDisk> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_PHYSICAL_DISK)?;
        // SAFETY: as in `size`.
        let disk = unsafe { info.get().Anonymous.PhysicalDisk };
        Ok(PhysicalDisk {
            logical_sector_size: disk.LogicalSectorSize,
            physical_sector_size: disk.PhysicalSectorSize,
            is_remote: flag(disk.IsRemote),
        })
    }

    /// The physical sector size a VHD reports to its users.
    pub fn vhd_physical_sector_size(&self) -> Result<u32> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_VHD_PHYSICAL_SECTOR_SIZE)?;
        // SAFETY: as in `size`.
        Ok(unsafe { info.get().Anonymous.VhdPhysicalSectorSize })
    }

    /// The smallest size the disk can shrink to without cutting a partition.
    pub fn smallest_safe_virtual_size(&self) -> Result<u64> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_SMALLEST_SAFE_VIRTUAL_SIZE)?;
        // SAFETY: as in `size`.
        Ok(unsafe { info.get().Anonymous.SmallestSafeVirtualSize })
    }

    /// How fragmented the file is, in percent.
    pub fn fragmentation_percentage(&self) -> Result<u32> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_FRAGMENTATION)?;
        // SAFETY: as in `size`.
        Ok(unsafe { info.get().Anonymous.FragmentationPercentage })
    }

    /// The ID that a VHDX got when it was created, and that a virtual machine
    /// sees.
    pub fn virtual_disk_id(&self) -> Result<Guid> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID)?;
        // SAFETY: as in `size`.
        Ok(from_guid(unsafe { info.get().Anonymous.VirtualDiskId }))
    }

    /// The resilient change tracking state.
    pub fn change_tracking(&self) -> Result<ChangeTracking> {
        let info = self.info(sys::GET_VIRTUAL_DISK_INFO_CHANGE_TRACKING_STATE)?;
        // SAFETY: as in `size`.
        let state = unsafe { &info.get().Anonymous.ChangeTrackingState };
        let id = info.tail(offset_of!(
            sys::GET_VIRTUAL_DISK_INFO,
            Anonymous.ChangeTrackingState.MostRecentId
        ));
        Ok(ChangeTracking {
            enabled: flag(state.Enabled),
            newer_changes: flag(state.NewerChanges),
            most_recent_id: wide::from_wide_lossy(id),
        })
    }

    fn set(
        &self,
        version: sys::SET_VIRTUAL_DISK_INFO_VERSION,
        fill: impl FnOnce(&mut sys::SET_VIRTUAL_DISK_INFO_0),
    ) -> Result<()> {
        let mut info = sys::SET_VIRTUAL_DISK_INFO {
            Version: version,
            ..Default::default()
        };
        fill(&mut info.Anonymous);
        // SAFETY: the handle is valid and the structure, with any path it
        // points to, lives for the call.
        check(unsafe { sys::SetVirtualDiskInformation(self.raw(), &info) })
    }

    /// Points a differencing disk at a new path of its parent, and makes it
    /// record the [`identifier`](Self::identifier) of the disk there. **Windows
    /// doesn't check that it's the same parent**, and with another one, the
    /// disk's data is useless.
    ///
    /// The disk has to be opened with [`OpenFlags::NO_PARENTS`](crate::OpenFlags::NO_PARENTS)
    /// if its parent isn't where it was, and it can't be attached.
    pub fn set_parent_path(&self, parent: impl AsRef<Path>) -> Result<()> {
        let parent = wide_path(parent.as_ref())?;
        self.set(sys::SET_VIRTUAL_DISK_INFO_PARENT_PATH, |info| {
            info.ParentFilePath = parent.as_ptr()
        })
    }

    /// Points a disk in the chain at a new path of its parent, as
    /// [`set_parent_path`](Self::set_parent_path) does for the disk itself. That
    /// one, the leaf of the chain, is at `child_depth` 1, and its parent at 2.
    pub fn set_parent_path_at_depth(
        &self,
        child_depth: u32,
        parent: impl AsRef<Path>,
    ) -> Result<()> {
        let parent = wide_path(parent.as_ref())?;
        self.set(sys::SET_VIRTUAL_DISK_INFO_PARENT_PATH_WITH_DEPTH, |info| {
            info.ParentPathWithDepthInfo = sys::SET_VIRTUAL_DISK_INFO_0_0 {
                ChildDepth: child_depth,
                ParentFilePath: parent.as_ptr(),
            };
        })
    }

    /// Points a differencing disk at the parent with this linkage ID, the
    /// parent's [`identifier`](Self::identifier), and this path, which starts at
    /// the folder of the disk itself: `base.vhdx` or `..\parents\base.vhdx`.
    ///
    /// The disk then only has this relative path of its parent. Windows looks for
    /// the parent when the disk is opened the next time, and that fails with
    /// `ERROR_FILE_CORRUPT` if there is none, or one with another ID.
    pub fn set_parent_locator(&self, linkage_id: Guid, parent: impl AsRef<Path>) -> Result<()> {
        let parent = parent.as_ref();
        // Windows stores any path as the relative one.
        let starts_elsewhere = matches!(
            parent.components().next(),
            None | Some(Component::Prefix(_) | Component::RootDir)
        );
        if starts_elsewhere {
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                format!("{parent:?} isn't a path from the disk's folder"),
            ));
        }
        let parent = wide::argument(parent)?;
        self.set(sys::SET_VIRTUAL_DISK_INFO_PARENT_LOCATOR, |info| {
            info.ParentLocator = sys::SET_VIRTUAL_DISK_INFO_0_1 {
                LinkageId: guid(linkage_id),
                ParentFilePath: parent.as_ptr(),
            };
        })
    }

    /// Sets the disk's [`identifier`](Self::identifier). For a VHDX, use
    /// [`set_virtual_disk_id`](Self::set_virtual_disk_id).
    pub fn set_identifier(&self, id: Guid) -> Result<()> {
        self.set(sys::SET_VIRTUAL_DISK_INFO_IDENTIFIER, |info| {
            info.UniqueIdentifier = guid(id)
        })
    }

    /// Sets the physical sector size that a VHDX file reports, 512 or 4096. A
    /// `.vhd` can't change it.
    pub fn set_physical_sector_size(&self, bytes: u32) -> Result<()> {
        self.set(sys::SET_VIRTUAL_DISK_INFO_PHYSICAL_SECTOR_SIZE, |info| {
            info.VhdPhysicalSectorSize = bytes
        })
    }

    /// Sets a VHDX's [`virtual_disk_id`](Self::virtual_disk_id).
    pub fn set_virtual_disk_id(&self, id: Guid) -> Result<()> {
        self.set(sys::SET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID, |info| {
            info.VirtualDiskId = guid(id)
        })
    }

    /// Turns resilient change tracking on or off. It needs a VHDX file.
    pub fn set_change_tracking(&self, enabled: bool) -> Result<()> {
        self.set(sys::SET_VIRTUAL_DISK_INFO_CHANGE_TRACKING_STATE, |info| {
            info.ChangeTrackingEnabled = enabled.into()
        })
    }

    /// The IDs of the disk's metadata items. VHDX files only.
    pub fn metadata_items(&self) -> Result<Vec<Guid>> {
        let mut items = vec![sys_guid_nil(); 16];
        loop {
            let mut count = items.len() as u32;
            // SAFETY: the buffer holds `count` GUIDs.
            let code = unsafe {
                sys::EnumerateVirtualDiskMetadata(self.raw(), &mut count, items.as_mut_ptr())
            };
            if too_small(code) && count as usize > items.len() {
                items.resize(count as usize, sys_guid_nil());
                continue;
            }
            check(code)?;
            items.truncate(count as usize);
            return Ok(items.into_iter().map(from_guid).collect());
        }
    }

    /// Reads a metadata item.
    pub fn metadata(&self, item: Guid) -> Result<Vec<u8>> {
        let item = guid(item);
        let mut data = vec![0u8; 256];
        loop {
            let mut size = data.len() as u32;
            // SAFETY: the buffer is writable for `size` bytes.
            let code = unsafe {
                sys::GetVirtualDiskMetadata(self.raw(), &item, &mut size, data.as_mut_ptr().cast())
            };
            if too_small(code) && size as usize > data.len() {
                data.resize(size as usize, 0);
                continue;
            }
            check(code)?;
            data.truncate(size as usize);
            return Ok(data);
        }
    }

    /// Writes a metadata item, of at most 1 MiB.
    pub fn set_metadata(&self, item: Guid, data: &[u8]) -> Result<()> {
        let item = guid(item);
        let size = u32::try_from(data.len()).map_err(|_| {
            Error::with_detail(codes::E_INVALIDARG, "metadata must be smaller than 4 GiB")
        })?;
        // SAFETY: the buffer is readable for `size` bytes.
        check(unsafe { sys::SetVirtualDiskMetadata(self.raw(), &item, size, data.as_ptr().cast()) })
    }

    /// Deletes a metadata item.
    pub fn delete_metadata(&self, item: Guid) -> Result<()> {
        let item = guid(item);
        // SAFETY: the handle is valid and the GUID lives for the call.
        check(unsafe { sys::DeleteVirtualDiskMetadata(self.raw(), &item) })
    }

    /// Takes a snapshot of a VHD set, with the ID `snapshot`. It is read-only,
    /// unless `flags` say otherwise.
    /// [`OpenOptions::snapshot_id`](crate::OpenOptions::snapshot_id) opens it.
    pub fn take_snapshot(&self, snapshot: Guid, flags: TakeSnapshotFlags) -> Result<()> {
        let mut parameters = sys::TAKE_SNAPSHOT_VHDSET_PARAMETERS {
            Version: sys::TAKE_SNAPSHOT_VHDSET_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.SnapshotId = guid(snapshot);
        let flags = flags.bits() as i32;
        // SAFETY: the handle is valid and the parameters live for the call.
        check(unsafe { sys::TakeSnapshotVhdSet(self.raw(), &parameters, flags) })
    }

    /// Deletes a snapshot of a VHD set.
    ///
    /// This succeeds too if there is no such snapshot.
    pub fn delete_snapshot(&self, snapshot: Guid, flags: DeleteSnapshotFlags) -> Result<()> {
        let mut parameters = sys::DELETE_SNAPSHOT_VHDSET_PARAMETERS {
            Version: sys::DELETE_SNAPSHOT_VHDSET_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.SnapshotId = guid(snapshot);
        let flags = flags.bits() as i32;
        // SAFETY: as in `take_snapshot`.
        check(unsafe { sys::DeleteSnapshotVhdSet(self.raw(), &parameters, flags) })
    }

    /// Goes back to `snapshot`, whose kind has to be in `flags`. It's a
    /// read-only one from then on, as the current state builds on it.
    ///
    /// The data since the last snapshot is kept as a writable snapshot with the
    /// ID `keep_current_as`. **Without one, it's lost.**
    pub fn apply_snapshot(
        &self,
        snapshot: Guid,
        keep_current_as: Option<Guid>,
        flags: ApplySnapshotFlags,
    ) -> Result<()> {
        if keep_current_as == Some(Guid::NIL) {
            // Windows takes it for none.
            return Err(Error::with_detail(
                codes::E_INVALIDARG,
                "a snapshot can't have the nil ID",
            ));
        }
        let mut parameters = sys::APPLY_SNAPSHOT_VHDSET_PARAMETERS {
            Version: sys::APPLY_SNAPSHOT_VHDSET_VERSION_1,
            ..Default::default()
        };
        parameters.Anonymous.Version1.SnapshotId = guid(snapshot);
        parameters.Anonymous.Version1.LeafSnapshotId = guid(keep_current_as.unwrap_or(Guid::NIL));
        let flags = flags.bits() as i32;
        // SAFETY: as in `take_snapshot`.
        check(unsafe { sys::ApplySnapshotVhdSet(self.raw(), &parameters, flags) })
    }

    fn modify_vhdset(
        &self,
        version: sys::MODIFY_VHDSET_VERSION,
        flags: ModifyVhdSetFlags,
        fill: impl FnOnce(&mut sys::MODIFY_VHDSET_PARAMETERS_0),
    ) -> Result<()> {
        let mut parameters = sys::MODIFY_VHDSET_PARAMETERS {
            Version: version,
            ..Default::default()
        };
        fill(&mut parameters.Anonymous);
        let flags = flags.bits() as i32;
        // SAFETY: as in `take_snapshot`; any path lives for the call.
        check(unsafe { sys::ModifyVhdSet(self.raw(), &parameters, flags) })
    }

    /// Records that the file of a snapshot of a VHD set has another name now.
    /// All files of a set are in its folder, so `file_name` has none.
    ///
    /// Without that file, the set only opens with
    /// [`OpenFlags::VHDSET_FILE_ONLY`](crate::OpenFlags::VHDSET_FILE_ONLY), which
    /// is enough for this. The files that build on a renamed one need to know it
    /// too, see [`set_parent_path`](Self::set_parent_path).
    pub fn set_snapshot_file(
        &self,
        snapshot: Guid,
        file_name: impl AsRef<Path>,
        flags: ModifyVhdSetFlags,
    ) -> Result<()> {
        let name = wide_file_name(file_name.as_ref())?;
        self.modify_vhdset(sys::MODIFY_VHDSET_SNAPSHOT_PATH, flags, |p| {
            p.SnapshotPath = sys::MODIFY_VHDSET_PARAMETERS_0_0 {
                SnapshotId: guid(snapshot),
                SnapshotFilePath: name.as_ptr(),
            };
        })
    }

    /// Removes a snapshot's entry from a VHD set without touching its file.
    pub fn remove_snapshot_entry(&self, snapshot: Guid, flags: ModifyVhdSetFlags) -> Result<()> {
        self.modify_vhdset(sys::MODIFY_VHDSET_REMOVE_SNAPSHOT, flags, |p| {
            p.SnapshotId = guid(snapshot)
        })
    }

    /// Like [`set_snapshot_file`](Self::set_snapshot_file), for the file with the
    /// current state of the set, which is the one that is written to.
    ///
    /// While that file is missing, don't open two snapshots of the set at once.
    /// Windows then keeps the set's file open, and this can't change it any more
    /// (seen on Windows Server 2022 and 2025).
    pub fn set_default_snapshot_file(&self, file_name: impl AsRef<Path>) -> Result<()> {
        let name = wide_file_name(file_name.as_ref())?;
        let (version, flags) = (
            sys::MODIFY_VHDSET_DEFAULT_SNAPSHOT_PATH,
            ModifyVhdSetFlags::empty(),
        );
        self.modify_vhdset(version, flags, |p| p.DefaultFilePath = name.as_ptr())
    }
}

/// The name of a file without its folder, NUL-terminated.
fn wide_file_name(name: &Path) -> Result<Vec<u16>> {
    let mut parts = name.components();
    let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) else {
        return Err(Error::with_detail(
            codes::E_INVALIDARG,
            format!("{name:?} isn't the name of a file without its folder"),
        ));
    };
    wide::argument(name)
}

const fn sys_guid_nil() -> windows_sys::core::GUID {
    guid(Guid::NIL)
}

/// The virtual disks that `object` is on, with
/// [`DependencyQuery::HOST_VOLUMES`], or the attached ones whose files are on
/// it, without.
///
/// `object` is a handle to a volume (`\\.\C:`) or a folder on it, or to a disk
/// with [`DependencyQuery::DISK_HANDLE`]. With
/// [`DependencyQuery::HOST_VOLUMES`], one that isn't on a virtual disk fails with
/// `ERROR_VIRTDISK_NOT_VIRTUAL_DISK`.
pub fn storage_dependencies(
    object: BorrowedHandle<'_>,
    query: DependencyQuery,
) -> Result<Vec<StorageDependency>> {
    let mut bytes = core::mem::size_of::<sys::STORAGE_DEPENDENCY_INFO>() + 4096;
    loop {
        let mut buffer = aligned_buffer(bytes);
        let info = buffer.as_mut_ptr().cast::<sys::STORAGE_DEPENDENCY_INFO>();
        // SAFETY: the buffer is aligned and large enough for the header.
        unsafe { (*info).Version = sys::STORAGE_DEPENDENCY_INFO_VERSION_2 };
        let size = (buffer.len() * 8) as u32;
        let mut used = 0u32;
        // SAFETY: the buffer is writable for `size` bytes.
        let code = unsafe {
            sys::GetStorageDependencyInformation(
                object.as_raw_handle(),
                query.bits() as i32,
                size,
                info,
                &mut used,
            )
        };
        if too_small(code) && used as usize > buffer.len() * 8 {
            bytes = used as usize;
            continue;
        }
        check(code)?;
        // SAFETY: the API filled the header and `NumberEntries` version 2
        // entries after it, whose strings point into the same buffer.
        let entries = unsafe {
            let count = (*info).NumberEntries as usize;
            let first = (&raw const (*info).Anonymous.Version2Entries)
                .cast::<sys::STORAGE_DEPENDENCY_INFO_TYPE_2>();
            core::slice::from_raw_parts(first, count)
        };
        let path = |ptr: *mut u16| {
            // SAFETY: each string is null or NUL-terminated inside the buffer.
            PathBuf::from(wide::os_from_wide(unsafe { wide::wide_slice(ptr) }))
        };
        // Windows leaves the last backslash out, which makes it the device.
        let volume = |ptr| {
            let mut volume = path(ptr).into_os_string();
            if !volume.is_empty() {
                volume.push("\\");
            }
            PathBuf::from(volume)
        };
        return Ok(entries
            .iter()
            .map(|entry| StorageDependency {
                flags: DependencyFlags::from_bits_retain(entry.DependencyTypeFlags as u32),
                provider_flags: entry.ProviderSpecificFlags,
                storage_type: from_storage_type(entry.VirtualStorageType),
                ancestor_level: entry.AncestorLevel,
                device_name: path(entry.DependencyDeviceName),
                host_volume_name: volume(entry.HostVolumeName),
                dependent_volume_name: volume(entry.DependentVolumeName),
                dependent_volume_relative_path: path(entry.DependentVolumeRelativePath),
            })
            .collect());
    }
}
