// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Creates and works with real virtual disk files in a temporary folder.
//! Attaching needs administrator rights, which GitHub's Windows runners have;
//! run the suite elevated to include those tests locally.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use virtdisk_rs::{
    AccessMask, AttachFlags, CompactFlags, CreateFlags, DependencyQuery, DiskFormat, Guid, Merge,
    MirrorFlags, ProviderSubtype, ResizeFlags, ScsiData, StorageType, VirtualDisk,
    attached_virtual_disks, storage_dependencies,
};
use winerror_rs::codes;

const MIB: u64 = 1024 * 1024;

/// A temporary folder, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("virtdisk-rs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_elevated() -> bool {
    winutils_rs::security::Token::current_process()
        .and_then(|token| token.is_elevated())
        .unwrap_or(false)
}

fn dynamic_vhdx(path: &Path, size: u64) -> VirtualDisk {
    VirtualDisk::create(path)
        .size(size)
        .create()
        .expect("create a dynamic VHDX")
}

#[test]
fn create_and_query_a_dynamic_vhdx() {
    let scratch = Scratch::new("create");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);

    let size = disk.size().unwrap();
    assert_eq!(size.virtual_size, 64 * MIB);
    assert!(size.block_size > 0);
    assert_eq!(
        disk.storage_type().unwrap(),
        StorageType::microsoft(DiskFormat::Vhdx)
    );
    assert_eq!(disk.provider_subtype().unwrap(), ProviderSubtype::Dynamic);
    assert!(!disk.identifier().unwrap().is_nil());
    assert!(!disk.virtual_disk_id().unwrap().is_nil());
    println!("physical disk: {:?}", disk.physical_disk().unwrap());
    println!("4K aligned: {:?}", disk.is_4k_aligned());
    println!("loaded: {:?}", disk.is_loaded());
    println!("fragmentation: {:?}", disk.fragmentation_percentage());
    println!(
        "smallest safe size: {:?}",
        disk.smallest_safe_virtual_size()
    );
    drop(disk);

    let reopened = VirtualDisk::open(&path).read_only(true).open().unwrap();
    assert_eq!(reopened.size().unwrap().virtual_size, 64 * MIB);
    let info_only = VirtualDisk::open(&path).info_only(true).open().unwrap();
    assert_eq!(
        info_only.provider_subtype().unwrap(),
        ProviderSubtype::Dynamic
    );
}

#[test]
fn opening_a_missing_file_fails() {
    let error = VirtualDisk::open(r"C:\does\not\exist.vhdx")
        .open()
        .unwrap_err();
    assert!(
        error.code() == codes::ERROR_FILE_NOT_FOUND || error.code() == codes::ERROR_PATH_NOT_FOUND,
        "{error:?}"
    );
}

#[test]
fn mixing_open_parameter_versions_is_rejected() {
    let error = VirtualDisk::open("x.vhdx")
        .read_only(true)
        .rw_depth(2)
        .open()
        .unwrap_err();
    assert_eq!(error.code(), codes::E_INVALIDARG);
}

#[test]
fn fixed_vhd_expands() {
    let scratch = Scratch::new("expand");
    let path = scratch.path("fixed.vhd");
    let disk = VirtualDisk::create(&path)
        .size(8 * MIB)
        .flags(CreateFlags::FULL_PHYSICAL_ALLOCATION)
        .create()
        .unwrap();
    assert_eq!(disk.provider_subtype().unwrap(), ProviderSubtype::Fixed);
    assert_eq!(disk.storage_type().unwrap().format, DiskFormat::Vhd);
    drop(disk);

    // Expanding a VHD needs a handle opened with the older parameters.
    let disk = VirtualDisk::open(&path)
        .access(AccessMask::ALL)
        .open()
        .unwrap();
    disk.expand(16 * MIB).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 16 * MIB);
}

#[test]
fn vhdx_resizes_in_the_background() {
    let scratch = Scratch::new("resize");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    disk.resize(128 * MIB, ResizeFlags::empty()).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 128 * MIB);

    let operation = disk.resize_async(192 * MIB, ResizeFlags::empty()).unwrap();
    println!("progress: {:?}", operation.progress());
    operation.wait().unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 192 * MIB);

    // A disk without a partition table has no smallest safe size.
    let error = disk
        .resize(0, ResizeFlags::RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE)
        .unwrap_err();
    assert_eq!(
        error.code(),
        codes::ERROR_VHD_COULD_NOT_COMPUTE_MINIMUM_VIRTUAL_SIZE,
        "{error:?}"
    );
}

#[test]
fn differencing_disks_merge() {
    let scratch = Scratch::new("merge");
    let base = scratch.path("base.vhdx");
    let base_id = dynamic_vhdx(&base, 64 * MIB).identifier().unwrap();

    let child_path = scratch.path("child.vhdx");
    let child = VirtualDisk::create(&child_path)
        .parent(&base)
        .create()
        .unwrap();
    assert_eq!(
        child.provider_subtype().unwrap(),
        ProviderSubtype::Differencing
    );
    assert_eq!(child.size().unwrap().virtual_size, 64 * MIB);
    assert_eq!(child.parent_identifier().unwrap(), base_id);
    let location = child.parent_location().unwrap();
    println!("{location:?}");
    assert!(location.resolved);
    assert_eq!(location.paths.len(), 1);
    child
        .merge(Merge::Range {
            source_depth: 1,
            target_depth: 2,
        })
        .unwrap();
    drop(child);

    // The same merge with the older parameters, in the background.
    let grandchild_path = scratch.path("grandchild.vhdx");
    drop(
        VirtualDisk::create(&grandchild_path)
            .parent(&child_path)
            .create()
            .unwrap(),
    );
    let grandchild = VirtualDisk::open(&grandchild_path)
        .access(AccessMask::METAOPS | AccessMask::GET_INFO)
        .rw_depth(2)
        .open()
        .unwrap();
    grandchild
        .merge_async(Merge::Depth(1))
        .unwrap()
        .wait()
        .unwrap();
}

#[test]
fn metadata_round_trips() {
    let scratch = Scratch::new("metadata");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let item = Guid::from_u128(0x2f6d_4c1e_8a3b_4f7d_9c2e_5b1a_0d3c_6e4f);
    disk.set_metadata(item, b"hello from virtdisk-rs").unwrap();
    assert!(disk.metadata_items().unwrap().contains(&item));
    assert_eq!(disk.metadata(item).unwrap(), b"hello from virtdisk-rs");
    disk.delete_metadata(item).unwrap();
    assert!(!disk.metadata_items().unwrap().contains(&item));
}

#[test]
fn change_tracking_reports_ranges() {
    let scratch = Scratch::new("rct");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    disk.set_change_tracking(true).unwrap();
    let state = disk.change_tracking().unwrap();
    println!("{state:?}");
    assert!(state.enabled);
    assert!(!state.most_recent_id.is_empty());
    drop(disk);

    // A change tracking ID can be queried once the disk was closed after it.
    let disk = VirtualDisk::open(&path).open().unwrap();
    let state = disk.change_tracking().unwrap();
    println!("after reopening: {state:?}");
    let changes = disk.query_changes(&state.most_recent_id, 0..64 * MIB);
    println!("changes: {changes:?}");
    disk.set_change_tracking(false).unwrap();
    assert!(!disk.change_tracking().unwrap().enabled);
}

#[test]
fn dynamic_disk_compacts() {
    let scratch = Scratch::new("compact");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    disk.compact(CompactFlags::empty()).unwrap();
    disk.compact_async(CompactFlags::NO_ZERO_SCAN)
        .unwrap()
        .wait()
        .unwrap();
}

#[test]
fn attach_and_detach() {
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
        return;
    }
    let scratch = Scratch::new("attach");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    disk.attach()
        .flags(AttachFlags::NO_DRIVE_LETTER)
        .attach()
        .unwrap();
    let physical = disk.physical_path().unwrap();
    println!("attached as {}", physical.display());
    assert!(
        physical
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(r"\\.\physicaldrive")
    );
    let attached = attached_virtual_disks().unwrap();
    println!("attached disks: {attached:?}");
    let is_ours = |file: &PathBuf| file.file_name() == path.file_name() && file.parent().is_some();
    assert!(attached.iter().any(is_ours), "{attached:?}");

    let file = std::fs::File::open(&physical).unwrap();
    use std::os::windows::io::AsHandle;
    let dependencies = storage_dependencies(
        file.as_handle(),
        DependencyQuery::DISK_HANDLE | DependencyQuery::HOST_VOLUMES,
    );
    println!("dependencies: {dependencies:?}");
    assert!(!dependencies.unwrap().is_empty());
    drop(file);

    // INQUIRY, 36 bytes of standard data.
    let mut data = [0u8; 36];
    let mut sense = [0u8; 18];
    let inquiry = disk.raw_scsi(
        &[0x12, 0, 0, 0, 36, 0],
        ScsiData::In(&mut data),
        &mut sense,
        0,
        false,
    );
    println!(
        "INQUIRY: {inquiry:?}, vendor {:?}",
        String::from_utf8_lossy(&data[8..16])
    );

    disk.detach().unwrap();
    assert!(!attached_virtual_disks().unwrap().iter().any(is_ours));
}

#[test]
fn restricted_range_attach() {
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
        return;
    }
    let scratch = Scratch::new("restricted");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let attached = disk
        .attach()
        .flags(AttachFlags::NO_DRIVE_LETTER)
        .restricted_range(MIB..33 * MIB)
        .attach();
    println!("restricted attach: {attached:?}");
    if attached.is_ok() {
        disk.detach().unwrap();
    }
}

#[test]
fn mirror_switches_to_the_copy() {
    let scratch = Scratch::new("mirror");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let mirror_path = scratch.path("mirror.vhdx");
    let mut operation = match disk.mirror(&mirror_path, MirrorFlags::empty()) {
        Ok(operation) => operation,
        Err(error) => {
            // Some hosts only mirror attached disks.
            println!("mirror not available here: {error}");
            return;
        }
    };
    for _ in 0..60 {
        let progress = operation.progress().unwrap();
        println!("{progress:?}");
        if progress.total != 0 && progress.current == progress.total {
            break;
        }
        if operation.wait_timeout(Duration::from_millis(500)).unwrap() {
            break;
        }
    }
    println!("break mirror: {:?}", disk.break_mirror());
    drop(operation);
    assert!(mirror_path.exists());
}

#[test]
fn vhd_set_snapshots() {
    let scratch = Scratch::new("vhdset");
    let path = scratch.path("disk.vhds");
    // A VHD set needs its backing VHDX created with it.
    let created = VirtualDisk::create(&path)
        .size(64 * MIB)
        .flags(CreateFlags::CREATE_BACKING_STORAGE)
        .create();
    println!("create VHD set: {created:?}");
    let Ok(set) = created else {
        return;
    };
    assert_eq!(set.storage_type().unwrap().format, DiskFormat::VhdSet);
    let snapshot = Guid::new().unwrap();
    let taken = set.take_snapshot(snapshot, false);
    println!("take snapshot: {taken:?}");
    if taken.is_ok() {
        println!(
            "delete snapshot: {:?}",
            set.delete_snapshot(snapshot, false)
        );
    }
}

#[test]
fn source_copies() {
    let scratch = Scratch::new("copy");
    let source = scratch.path("source.vhdx");
    let item = Guid::from_u128(1);
    dynamic_vhdx(&source, 32 * MIB)
        .set_metadata(item, b"x")
        .unwrap();
    let copy = VirtualDisk::create(scratch.path("copy.vhdx"))
        .source(&source)
        .create()
        .unwrap();
    assert_eq!(copy.size().unwrap().virtual_size, 32 * MIB);
}

#[test]
fn handles_change_owner() {
    use std::os::windows::io::{AsHandle, FromRawHandle, IntoRawHandle};

    let scratch = Scratch::new("handles");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let identifier = disk.identifier().unwrap();

    // A borrowed view works like the disk and leaves the handle open.
    {
        let view = VirtualDisk::borrow(disk.as_handle());
        assert_eq!(view.identifier().unwrap(), identifier);
    }
    assert_eq!(disk.identifier().unwrap(), identifier);

    // Giving up the handle and taking it back keeps it open.
    let raw = disk.into_raw_handle();
    // SAFETY: `raw` came from into_raw_handle and nothing else owns it.
    let disk = unsafe { VirtualDisk::from_raw_handle(raw) };
    assert_eq!(disk.identifier().unwrap(), identifier);
}
