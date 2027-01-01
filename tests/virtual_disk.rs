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

mod common;

use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::windows::io::AsHandle;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use common::{CompletionPort, MIB, Scratch, is_admin, is_attached, same_file};
use virtdisk_rs::{
    AccessMask, ApplySnapshotFlags, AttachFlags, CompactFlags, CreateFlags, DeleteSnapshotFlags,
    DependencyQuery, DiskAttributes, DiskFormat, ExpandFlags, ForkFlags, Guid, Merge, MirrorFlags,
    ModifyVhdSetFlags, OpenFlags, Operation, Partition, ProviderSubtype, ResizeFlags,
    SecurityDescriptor, StorageType, TakeSnapshotFlags, VirtualDisk, codes, storage_dependencies,
};
use winutils_rs::sync::{Event, Wait};

fn dynamic_vhdx(path: &Path, size: u64) -> VirtualDisk {
    VirtualDisk::create(path)
        .size(size)
        .create()
        .expect("create a dynamic VHDX")
}

/// Attaches the disk while `work` uses its device.
fn with_device(disk: &VirtualDisk, work: impl FnOnce(&mut std::fs::File)) {
    disk.attach()
        .flags(AttachFlags::NO_DRIVE_LETTER)
        .attach()
        .unwrap();
    disk.disk().unwrap().set_online().unwrap();
    let mut device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(disk.physical_path().unwrap())
        .unwrap();
    work(&mut device);
    drop(device);
    disk.detach().unwrap();
}

/// Fills the MiB at `offset` of the disk with `byte`.
fn fill(disk: &VirtualDisk, offset: u64, byte: u8) {
    with_device(disk, |device| {
        device.seek(SeekFrom::Start(offset)).unwrap();
        device.write_all(&[byte; MIB as usize]).unwrap();
        device.sync_all().unwrap();
    });
}

/// What the MiB at each of `offsets` of the disk is filled with.
fn filled_with<const N: usize>(disk: &VirtualDisk, offsets: [u64; N]) -> [u8; N] {
    let mut bytes = [0; N];
    with_device(disk, |device| {
        for (offset, byte) in offsets.into_iter().zip(&mut bytes) {
            let mut data = vec![0; MIB as usize];
            device.seek(SeekFrom::Start(offset)).unwrap();
            device.read_exact(&mut data).unwrap();
            *byte = data[0];
            assert!(data.iter().all(|other| other == byte));
        }
    });
    bytes
}

/// Waits until a mirror or a fork has copied everything.
fn wait_for_copy(operation: &mut Operation) {
    for _ in 0..600 {
        let progress = operation.progress().unwrap();
        println!("{progress:?}");
        if progress.is_complete() {
            return;
        }
        assert!(!operation.wait_timeout(Duration::from_millis(100)).unwrap());
    }
    panic!("the copy takes too long");
}

/// Whether `ranges` have all of `wanted` in one of them.
fn covers(ranges: &[Range<u64>], wanted: Range<u64>) -> bool {
    ranges
        .iter()
        .any(|range| range.start <= wanted.start && range.end >= wanted.end)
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
    disk.expand(16 * MIB, ExpandFlags::empty()).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 16 * MIB);
    disk.expand(24 * MIB, ExpandFlags::NOTIFY_CHANGE).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 24 * MIB);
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

/// Nobody who reads from the caller's port would know this crate's calls.
#[test]
fn leaves_the_completion_port_of_a_handle_alone() {
    let scratch = Scratch::new("port");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let port = CompletionPort::new(disk.as_handle());
    let disk = VirtualDisk::borrow(disk.as_handle());
    let operation = disk.resize_async(128 * MIB, ResizeFlags::empty()).unwrap();
    operation.wait().unwrap();
    disk.resize(192 * MIB, ResizeFlags::empty()).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 192 * MIB);
    assert!(!port.got_one());
}

#[test]
fn a_cancelled_operation_keeps_its_result() {
    let scratch = Scratch::new("cancel");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    // A mirror runs until it's told to stop.
    let mut mirror = disk
        .mirror(scratch.path("mirror.vhdx"), MirrorFlags::empty())
        .unwrap();
    assert!(!mirror.wait_timeout(Duration::from_millis(200)).unwrap());
    assert!(!mirror.is_finished());
    // The caller gets the event, but only Windows can set it.
    let event = Event::from(mirror.event().try_clone_to_owned().unwrap());
    let error = event.set().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_ACCESS_DENIED, "{error:?}");
    assert_eq!(event.wait(Some(Duration::ZERO)).unwrap(), Wait::TimedOut);
    mirror.cancel().unwrap();
    for _ in 0..2 {
        let error = mirror.wait_timeout(Duration::from_secs(60)).unwrap_err();
        assert_eq!(error.code(), codes::ERROR_OPERATION_ABORTED, "{error:?}");
    }
    assert!(mirror.is_finished());
    assert_eq!(event.wait(Some(Duration::ZERO)).unwrap(), Wait::Signaled);
    // There's nothing left to cancel, which isn't an error.
    mirror.cancel().unwrap();
    let error = mirror.wait().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_OPERATION_ABORTED, "{error:?}");
    // The disk still uses its own file.
    assert_eq!(disk.size().unwrap().virtual_size, 64 * MIB);
}

#[test]
fn operations_are_sent_between_threads() {
    fn check<T: Send + Sync + 'static>() {}
    check::<Operation>();
    check::<Operation<VirtualDisk>>();
}

#[test]
fn an_operation_outlives_its_disk() {
    let scratch = Scratch::new("outlives");
    let path = scratch.path("disk.vhdx");
    let mirror = scratch.path("mirror.vhdx");
    let mut operation = dynamic_vhdx(&path, 64 * MIB)
        .mirror(&mirror, MirrorFlags::empty())
        .unwrap();
    wait_for_copy(&mut operation);
    // The disk is still open.
    std::fs::remove_file(&path).unwrap_err();
    drop(operation);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_fixed_disk_is_created_in_the_background() {
    let scratch = Scratch::new("create-async");
    let path = scratch.path("fixed.vhdx");
    let operation = VirtualDisk::create(&path)
        .size(64 * MIB)
        .flags(CreateFlags::FULL_PHYSICAL_ALLOCATION)
        .create_async()
        .unwrap();
    println!("progress: {:?}", operation.progress());
    let disk = operation.wait().unwrap();
    assert_eq!(disk.provider_subtype().unwrap(), ProviderSubtype::Fixed);
    assert_eq!(disk.size().unwrap().virtual_size, 64 * MIB);
    drop(disk);
    assert!(std::fs::metadata(&path).unwrap().len() > 64 * MIB);

    // One that fails right away does so here.
    let error = VirtualDisk::create(&path)
        .size(64 * MIB)
        .create_async()
        .unwrap_err();
    assert_eq!(error.code(), codes::ERROR_FILE_EXISTS, "{error:?}");
}

#[test]
fn differencing_disks_know_their_parents() {
    let scratch = Scratch::new("parents");
    let base = scratch.path("base.vhdx");
    let base_id = dynamic_vhdx(&base, 64 * MIB).identifier().unwrap();
    let child = VirtualDisk::create(scratch.path("child.vhdx"))
        .parent_with_type(&base, StorageType::microsoft(DiskFormat::Vhdx))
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
    assert!(same_file(&location.paths[0], &base));
}

#[test]
fn differencing_disks_merge() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("merge");
    let [base, child, grandchild] =
        ["base.vhdx", "child.vhdx", "grandchild.vhdx"].map(|name| scratch.path(name));
    let offsets = [8 * MIB, 16 * MIB, 24 * MIB];
    fill(&dynamic_vhdx(&base, 64 * MIB), offsets[0], 1);
    let over = |parent: &Path, path: &Path| {
        let disk = VirtualDisk::create(path).parent(parent).create().unwrap();
        assert_eq!(disk.size().unwrap().virtual_size, 64 * MIB);
        disk
    };
    fill(&over(&base, &child), offsets[1], 2);
    fill(&over(&child, &grandchild), offsets[2], 3);

    let open = |path: &Path| VirtualDisk::open(path).open().unwrap();
    assert_eq!(filled_with(&open(&grandchild), offsets), [1, 2, 3]);
    // The grandchild into the child, and both into the base with the older
    // parameters, in the background.
    let (source_depth, target_depth) = (1, 2);
    open(&grandchild)
        .merge(Merge::Range {
            source_depth,
            target_depth,
        })
        .unwrap();
    assert_eq!(filled_with(&open(&child), offsets), [1, 2, 3]);
    let options = VirtualDisk::open(&child).rw_depth(2);
    let disk = options.access(AccessMask::METAOPS | AccessMask::GET_INFO);
    let merge = disk.open().unwrap().merge_async(Merge::Depth(1)).unwrap();
    merge.wait().unwrap();
    assert_eq!(filled_with(&open(&base), offsets), [1, 2, 3]);
}

/// The way to `path` from the current folder, which must be on the same drive.
fn from_here(path: &Path) -> PathBuf {
    let here = std::env::current_dir().unwrap();
    assert_eq!(here.components().next(), path.components().next());
    let up = here.components().skip(2).map(|_| Component::ParentDir);
    up.chain(path.components().skip(2)).collect()
}

/// Where a disk finds its parent.
#[test]
fn a_chain_of_disks_moves() {
    let scratch = Scratch::in_folder(Path::new(env!("CARGO_TARGET_TMPDIR")), "moves");
    let folder = scratch.path("first");
    std::fs::create_dir(&folder).unwrap();
    // With relative paths.
    let [base, child] = ["base.vhdx", "child.vhdx"].map(|name| from_here(&folder.join(name)));
    assert!(base.is_relative(), "{base:?}");
    drop(dynamic_vhdx(&base, 64 * MIB));
    let child = VirtualDisk::create(&child).parent(&base).create();
    let parent_of = |disk: &VirtualDisk| {
        let location = disk.parent_location().unwrap();
        println!("{location:?}");
        assert!(location.resolved, "{location:?}");
        location.paths[0].clone()
    };
    let parent = parent_of(&child.unwrap());
    assert!(parent.is_absolute(), "{parent:?}");
    assert!(same_file(&parent, &folder.join("base.vhdx")));

    // Both files move together.
    let moved = scratch.path("second");
    std::fs::rename(&folder, &moved).unwrap();
    let child = VirtualDisk::open(moved.join("child.vhdx")).open().unwrap();
    let parent = parent_of(&child);
    assert!(same_file(&parent, &moved.join("base.vhdx")));
    drop(child);

    // Only the parent moves, and its children have to be told.
    let open = |flags| VirtualDisk::open(moved.join("child.vhdx")).flags(flags);
    let missing = codes::ERROR_VHD_PARENT_VHD_NOT_FOUND;
    let move_parent = |from: &str, to: &str, missing| {
        let to = moved.join(to);
        std::fs::rename(moved.join(from), &to).unwrap();
        let error = open(OpenFlags::empty()).open().unwrap_err();
        assert_eq!(error.code(), missing, "{error:?}");
        (open(OpenFlags::NO_PARENTS).open().unwrap(), to)
    };
    let found = |parent: &Path| {
        let child = open(OpenFlags::empty()).open().unwrap();
        assert!(same_file(&parent_of(&child), parent));
    };
    let (child, parent) = move_parent("base.vhdx", "b.vhdx", missing);
    let location = child.parent_location().unwrap();
    println!("{location:?}");
    child.set_parent_path(&parent).unwrap();
    drop(child);
    found(&parent);
    let (child, parent) = move_parent("b.vhdx", "c.vhdx", missing);
    child.set_parent_path_at_depth(1, &parent).unwrap();
    drop(child);
    found(&parent);
    let (child, parent) = move_parent("c.vhdx", "d.vhdx", missing);
    let id = {
        let parent = VirtualDisk::open(&parent).read_only(true).open();
        parent.unwrap().identifier().unwrap()
    };
    for elsewhere in [&parent, Path::new(r"\d.vhdx"), Path::new("")] {
        let error = child.set_parent_locator(id, elsewhere).unwrap_err();
        assert_eq!(error.code(), codes::E_INVALIDARG, "{error:?}");
    }
    child.set_parent_locator(id, "d.vhdx").unwrap();
    drop(child);
    found(&parent);

    // Or a disk that is opened read-only gets its parent each time.
    let missing = codes::ERROR_FILE_CORRUPT;
    let (child, parent) = move_parent("d.vhdx", "e.vhdx", missing);
    drop(child);
    let open = open(OpenFlags::CUSTOM_DIFF_CHAIN);
    let error = open.clone().open().unwrap_err();
    assert_eq!(error.code(), codes::E_INVALIDARG, "{error:?}");
    let child = open.read_only(true).open().unwrap();
    child.add_parent(&parent).unwrap();
    assert_eq!(child.size().unwrap().virtual_size, 64 * MIB);
    if is_admin() {
        let flags = AttachFlags::READ_ONLY | AttachFlags::NO_DRIVE_LETTER;
        child.attach().flags(flags).attach().unwrap();
        assert_eq!(child.disk().unwrap().length().unwrap(), 64 * MIB);
    }
}

#[test]
fn identifiers_of_a_disk() {
    let scratch = Scratch::new("ids");
    let [first, second] = [1u128, 2].map(|n| Guid::from_u128(n << 64 | 7));
    for name in ["disk.vhd", "disk.vhdx"] {
        let path = scratch.path(name);
        let options = VirtualDisk::create(&path).size(64 * MIB);
        let disk = options.unique_id(first).create().unwrap();
        println!(
            "{name}: {:?}, {:?}",
            disk.identifier(),
            disk.virtual_disk_id()
        );
        if name == "disk.vhd" {
            assert_eq!(disk.identifier().unwrap(), first);
            disk.set_identifier(second).unwrap();
            assert_eq!(disk.identifier().unwrap(), second);
            continue;
        }
        assert_eq!(disk.virtual_disk_id().unwrap(), first);
        disk.set_virtual_disk_id(second).unwrap();
        assert_eq!(disk.virtual_disk_id().unwrap(), second);
        if !is_admin() {
            return;
        }
        // Only the ID of the data changes with the data.
        let before = disk.identifier().unwrap();
        fill(&disk, 8 * MIB, 7);
        drop(disk);
        let disk = VirtualDisk::open(&path).open().unwrap();
        assert_ne!(disk.identifier().unwrap(), before);
        assert_eq!(disk.virtual_disk_id().unwrap(), second);
        // A copy has both.
        let ids = [disk.identifier(), disk.virtual_disk_id()].map(Result::unwrap);
        drop(disk);
        let copy = scratch.path("copy.vhdx");
        std::fs::copy(&path, &copy).unwrap();
        let copy = VirtualDisk::open(&copy).read_only(true).open().unwrap();
        let copied = [copy.identifier(), copy.virtual_disk_id()].map(Result::unwrap);
        assert_eq!(copied, ids);
    }
}

#[test]
fn sector_sizes_of_a_disk() {
    let scratch = Scratch::new("sectors");
    let create = |name: &str, bytes| {
        let options = VirtualDisk::create(scratch.path(name)).size(64 * MIB);
        options.physical_sector_size(bytes).create()
    };
    let disk = create("disk.vhdx", 512).unwrap();
    assert_eq!(disk.size().unwrap().sector_size, 512);
    assert_eq!(disk.vhd_physical_sector_size().unwrap(), 512);
    disk.set_physical_sector_size(4096).unwrap();
    assert_eq!(disk.vhd_physical_sector_size().unwrap(), 4096);

    // A `.vhd` only has the small ones.
    let disk = create("disk.vhd", 512).unwrap();
    assert_eq!(disk.vhd_physical_sector_size().unwrap(), 512);
    let errors = [
        disk.set_physical_sector_size(4096).unwrap_err(),
        create("large.vhd", 4096).unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.code(), codes::ERROR_INVALID_PARAMETER, "{error:?}");
    }
}

#[test]
fn a_new_file_gets_its_security() {
    let scratch = Scratch::new("security");
    let path = scratch.path("disk.vhdx");
    // Nobody has the last one.
    let sddl = "D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FA;;;OW)(A;;FR;;;S-1-5-21-1-2-3-4)";
    let security = SecurityDescriptor::from_sddl(sddl).unwrap();
    let options = VirtualDisk::create(&path).size(64 * MIB);
    drop(options.security_descriptor(&security).create().unwrap());
    let command = std::process::Command::new("icacls").arg(&path).output();
    let list = String::from_utf8_lossy(&command.unwrap().stdout).into_owned();
    println!("{list}");
    assert!(list.contains("S-1-5-21-1-2-3-4"));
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

    // More data and more items than the first try has room for.
    let data: Vec<u8> = (0..10_000).map(|n| n as u8).collect();
    let items: Vec<Guid> = (1..=20).map(Guid::from_u128).collect();
    for item in &items {
        disk.set_metadata(*item, &data).unwrap();
    }
    assert_eq!(disk.metadata(items[0]).unwrap(), data);
    let all = disk.metadata_items().unwrap();
    assert!(items.iter().all(|item| all.contains(item)), "{all:?}");
}

#[test]
fn change_tracking_reports_ranges() {
    let scratch = Scratch::new("rct");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    disk.set_change_tracking(true).unwrap();
    let before = disk.change_tracking().unwrap();
    println!("{before:?}");
    assert!(before.enabled && !before.newer_changes);
    let id = &before.most_recent_id;
    // Such as rctX:764b341f:10e3:4979:b874:721914c8aab9:00000000.
    assert!(id.starts_with("rct") && id.len() > 40, "{id}");
    assert_eq!(disk.query_changes(id, 0..64 * MIB).unwrap(), []);
    if !is_admin() {
        return;
    }
    let check = |disk: &VirtualDisk| {
        let now = disk.change_tracking().unwrap();
        assert!(now.newer_changes, "{now:?}");
        assert_eq!(now.most_recent_id, *id);
        let changes = disk.query_changes(id, 0..64 * MIB).unwrap();
        println!("changes: {changes:?}");
        assert!(covers(&changes, 8 * MIB..9 * MIB), "{changes:?}");
        assert!(!covers(&changes, 32 * MIB..33 * MIB), "{changes:?}");
        // Only a part of the disk.
        assert_eq!(disk.query_changes(id, 16 * MIB..64 * MIB).unwrap(), []);
    };
    fill(&disk, 8 * MIB, 7);
    check(&disk);
    drop(disk);
    let disk = VirtualDisk::open(&path).open().unwrap();
    check(&disk);

    let error = disk.query_changes("rctX:0", 0..64 * MIB).unwrap_err();
    assert_eq!(
        error.code(),
        codes::ERROR_VHD_INVALID_CHANGE_TRACKING_ID,
        "{error:?}"
    );
    disk.set_change_tracking(false).unwrap();
    assert!(!disk.change_tracking().unwrap().enabled);
}

#[test]
fn dynamic_disk_compacts() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("compact");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 256 * MIB);
    let length = || std::fs::metadata(&path).unwrap().len();
    fill(&disk, 100 * MIB, 7);
    fill(&disk, 200 * MIB, 7);
    let full = length();
    // A block of zeros is as good as none.
    fill(&disk, 100 * MIB, 0);
    println!("{} bytes, then {}", full, length());
    let operation = disk.compact_async(CompactFlags::NO_ZERO_SCAN).unwrap();
    operation.wait().unwrap();
    println!("without a scan: {}", length());
    assert!(length() >= full);
    disk.compact(CompactFlags::empty()).unwrap();
    println!("with one: {}", length());
    assert!(length() < full);
    assert_eq!(filled_with(&disk, [100 * MIB, 200 * MIB]), [0, 7]);
}

#[test]
fn attach_and_detach() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("attach");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    println!("loaded: {:?}", disk.is_loaded());
    disk.attach()
        .flags(AttachFlags::NO_DRIVE_LETTER)
        .attach()
        .unwrap();
    println!("loaded: {:?}", disk.is_loaded());
    let physical = disk.physical_path().unwrap();
    println!("attached as {}", physical.display());
    assert!(
        physical
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(r"\\.\physicaldrive")
    );
    assert!(is_attached(&path));

    let device = disk.disk().unwrap();
    let dependencies = storage_dependencies(
        device.as_handle(),
        DependencyQuery::DISK_HANDLE | DependencyQuery::HOST_VOLUMES,
    )
    .unwrap();
    println!("dependencies: {dependencies:?}");
    assert_eq!(dependencies.len(), 1);
    assert_eq!(
        dependencies[0].storage_type,
        StorageType::microsoft(DiskFormat::Vhdx)
    );
    assert!(same_file(
        &dependencies[0].dependent_volume_relative_path,
        &path
    ));

    // INQUIRY, for 36 bytes of standard data.
    let (mut data, mut sense) = ([0u8; 36], [0u8; 18]);
    let inquiry = disk
        .raw_scsi(&[0x12, 0, 0, 0, 36, 0])
        .data_in(&mut data)
        .sense(&mut sense)
        .send();
    println!("INQUIRY: {inquiry:?}, {data:?}");
    let both_ways = disk.raw_scsi(&[0]).srb_flags(0x40).send().unwrap_err();
    assert_eq!(both_ways.code(), codes::E_INVALIDARG);

    // A handle to the device doesn't keep the disk.
    disk.detach().unwrap();
    assert!(!is_attached(&path));
    println!("the device now: {:?}", device.length());
    device.length().unwrap_err();
}

#[test]
fn a_disk_stays_attached_as_long_as_its_handles() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("lifetime");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    let attach = |disk: &VirtualDisk, flags| {
        let options = disk.attach().flags(flags | AttachFlags::NO_DRIVE_LETTER);
        options.attach().unwrap();
        assert!(is_attached(&path));
    };
    attach(&disk, AttachFlags::empty());
    let operation = disk.mirror(scratch.path("mirror.vhdx"), MirrorFlags::empty());
    drop(disk);
    println!("attached with an operation: {}", is_attached(&path));
    assert!(is_attached(&path));
    drop(operation);
    assert!(!is_attached(&path));

    // Until it's detached, by whoever opens it.
    let disk = VirtualDisk::open(&path).open().unwrap();
    attach(&disk, AttachFlags::PERMANENT_LIFETIME);
    drop(disk);
    assert!(is_attached(&path));
    let disk = VirtualDisk::open(&path).open().unwrap();
    println!("attached as {:?}", disk.physical_path());
    disk.detach().unwrap();
    assert!(!is_attached(&path));
}

#[test]
fn a_range_of_a_disk_is_attached() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("restricted");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    fill(&disk, 8 * MIB, 7);
    // Only without Plug and Play.
    let range = 8 * MIB..40 * MIB;
    let options = disk.attach().restricted_range(range.clone());
    let error = options.attach().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_INVALID_PARAMETER, "{error:?}");
    let options = disk.attach().flags(AttachFlags::NON_PNP);
    options.restricted_range(range).attach().unwrap();
    let device = disk.physical_path().unwrap();
    println!("attached as {}", device.display());
    assert_eq!(disk.disk().unwrap().length().unwrap(), 32 * MIB);
    let mut start = vec![0; 4096];
    let mut device = std::fs::File::open(device).unwrap();
    device.read_exact(&mut start).unwrap();
    assert_eq!(start, vec![7; 4096]);
    drop(device);
    disk.detach().unwrap();
}

#[test]
fn iso_images_attach_read_only() {
    let scratch = Scratch::new("iso");
    let path = scratch.path("disc.iso");
    // The least that is an ISO 9660 image: a volume descriptor, and the end of
    // the descriptors, after 16 empty sectors.
    let mut image = vec![0u8; 64 * 2048];
    for (sector, kind) in [(16, 1), (17, 255)] {
        let descriptor = &mut image[sector * 2048..];
        descriptor[0] = kind;
        descriptor[1..6].copy_from_slice(b"CD001");
        descriptor[6] = 1;
    }
    std::fs::write(&path, &image).unwrap();
    let error = VirtualDisk::open(&path).open().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_INVALID_PARAMETER, "{error:?}");
    let disc = VirtualDisk::open(&path).read_only(true).open().unwrap();
    assert_eq!(
        disc.storage_type().unwrap(),
        StorageType::microsoft(DiskFormat::Iso)
    );
    let size = disc.size().unwrap();
    assert_eq!((size.virtual_size, size.sector_size), (64 * 2048, 2048));
    if !is_admin() {
        return;
    }
    let flags = AttachFlags::READ_ONLY | AttachFlags::NO_DRIVE_LETTER;
    disc.attach().flags(flags).attach().unwrap();
    let device = disc.physical_path().unwrap();
    println!("attached as {}", device.display());
    let device = device.to_string_lossy().to_ascii_lowercase();
    assert!(device.starts_with(r"\\.\cdrom"), "{device}");
    disc.detach().unwrap();
}

#[test]
fn mirror_switches_to_the_copy() {
    let scratch = Scratch::new("mirror");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    let mirror = scratch.path("mirror.vhdx");
    let mut operation = disk.mirror(&mirror, MirrorFlags::empty()).unwrap();
    wait_for_copy(&mut operation);
    disk.break_mirror().unwrap();
    operation.wait().unwrap();

    // The disk uses the new file, and the old one is free.
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&mirror).unwrap_err();
    let item = Guid::from_u128(1);
    disk.set_metadata(item, b"x").unwrap();
    drop(disk);
    let disk = VirtualDisk::open(&mirror).open().unwrap();
    assert_eq!(disk.metadata(item).unwrap(), b"x");
}

#[test]
fn fork_leaves_the_original_behind() {
    let scratch = Scratch::new("fork");
    let path = scratch.path("disk.vhdx");
    let disk = dynamic_vhdx(&path, 64 * MIB);
    let [before, after] = [1, 2].map(Guid::from_u128);
    disk.set_metadata(before, b"x").unwrap();
    let forked = scratch.path("forked.vhdx");
    let mut operation = disk.fork(&forked, ForkFlags::empty()).unwrap();
    wait_for_copy(&mut operation);
    disk.complete_fork().unwrap();
    operation.wait().unwrap();

    disk.set_metadata(after, b"x").unwrap();
    drop(disk);
    let items = |path: &Path| {
        let disk = VirtualDisk::open(path).open().unwrap();
        let items = disk.metadata_items().unwrap();
        [before, after].map(|item| items.contains(&item))
    };
    assert_eq!(items(&path), [true, false]);
    assert_eq!(items(&forked), [true, true]);
}

#[test]
fn windows_ends_an_operation_with_its_thread() {
    let scratch = Scratch::new("thread");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    let mirror = scratch.path("mirror.vhdx");
    let operation = std::thread::scope(|scope| {
        let start = || disk.mirror(&mirror, MirrorFlags::empty()).unwrap();
        scope.spawn(start).join().unwrap()
    });
    let error = operation.wait().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_OPERATION_ABORTED, "{error:?}");
}

#[test]
fn vhd_set_snapshots() {
    let scratch = Scratch::new("vhdset");
    let path = scratch.path("disk.vhds");
    // A VHD set needs its backing VHDX created with it.
    let set = VirtualDisk::create(&path)
        .size(64 * MIB)
        .flags(CreateFlags::CREATE_BACKING_STORAGE)
        .create()
        .unwrap();
    assert_eq!(set.storage_type().unwrap().format, DiskFormat::VhdSet);
    let [first, second, kept] = [1u128, 2, 3].map(|n| Guid::from_u128(n << 64 | 7));
    set.take_snapshot(first, TakeSnapshotFlags::empty())
        .unwrap();
    set.take_snapshot(second, TakeSnapshotFlags::empty())
        .unwrap();
    // Back to the first one, with what came after it kept.
    let read_only = ApplySnapshotFlags::empty();
    let error = set.apply_snapshot(first, Some(Guid::NIL), read_only);
    assert_eq!(error.unwrap_err().code(), codes::E_INVALIDARG);
    set.apply_snapshot(first, Some(kept), read_only).unwrap();
    drop(set);

    // Read-only snapshots only open that way, and writable ones only without it.
    let opens = |snapshot| {
        [true, false].map(|read_only| {
            let disk = VirtualDisk::open(&path)
                .snapshot_id(snapshot)
                .read_only(read_only)
                .open();
            match &disk {
                Ok(disk) => assert_eq!(disk.size().unwrap().virtual_size, 64 * MIB),
                Err(error) => assert_eq!(error.code(), codes::ERROR_NOT_FOUND),
            }
            disk.is_ok()
        })
    };
    assert_eq!(opens(first), [true, false]);
    assert_eq!(opens(second), [true, false]);
    assert_eq!(opens(kept), [false, true]);

    let set = VirtualDisk::open(&path).open().unwrap();
    set.delete_snapshot(second, DeleteSnapshotFlags::empty())
        .unwrap();
    assert_eq!(opens(second), [false, false]);
    // One that the current state builds on can't be written to any more.
    set.apply_snapshot(kept, None, ApplySnapshotFlags::WRITEABLE)
        .unwrap();
    assert_eq!(opens(kept), [true, false]);
    set.apply_snapshot(kept, None, read_only).unwrap();
}

/// A set has to be told when one of its files gets another name.
#[test]
fn vhd_set_files_are_renamed() {
    let scratch = Scratch::new("vhdset-files");
    let path = scratch.path("disk.vhds");
    let options = VirtualDisk::create(&path).size(64 * MIB);
    let options = options.backing_storage_type(StorageType::microsoft(DiskFormat::Vhdx));
    let set = options.flags(CreateFlags::CREATE_BACKING_STORAGE);
    let set = set.create().unwrap();
    let [first, second] = [1u128, 2].map(|n| Guid::from_u128(n << 64 | 7));
    set.take_snapshot(first, TakeSnapshotFlags::empty())
        .unwrap();
    set.take_snapshot(second, TakeSnapshotFlags::WRITEABLE)
        .unwrap();
    drop(set);

    // Whether the current state and the two snapshots open, one after the
    // other.
    let opens = || {
        let set = || VirtualDisk::open(&path);
        [
            set().open().is_ok(),
            set().snapshot_id(first).read_only(true).open().is_ok(),
            set().snapshot_id(second).open().is_ok(),
        ]
    };
    assert_eq!(opens(), [true; 3]);
    // Renames the file that only those need that don't open without it.
    let rename = |without: [bool; 3], to: &str| {
        let to = scratch.path(to);
        for file in std::fs::read_dir(&scratch.0).unwrap() {
            let file = file.unwrap().path();
            if file == path {
                continue;
            }
            std::fs::rename(&file, &to).unwrap();
            if opens() == without {
                println!("{} is {} now", file.display(), to.display());
                return;
            }
            std::fs::rename(&to, &file).unwrap();
        }
        panic!("no file is only for {without:?}");
    };
    let set_only = || {
        let set = VirtualDisk::open(&path).flags(OpenFlags::VHDSET_FILE_ONLY);
        set.open().unwrap()
    };
    rename([false, true, true], "current.avhdx");
    set_only()
        .set_default_snapshot_file("current.avhdx")
        .unwrap();
    assert_eq!(opens(), [true; 3]);
    rename([true, true, false], "second.avhdx");
    let writeable = ModifyVhdSetFlags::WRITEABLE_SNAPSHOT;
    set_only()
        .set_snapshot_file(second, "second.avhdx", writeable)
        .unwrap();
    assert_eq!(opens(), [true; 3]);

    // Windows refuses a file with a folder too, but doesn't say why.
    let absolute = scratch.path("second.avhdx");
    for name in [&absolute, Path::new(r"..\second.avhdx"), Path::new("")] {
        let error = set_only()
            .set_snapshot_file(second, name, writeable)
            .unwrap_err();
        assert_eq!(error.code(), codes::E_INVALIDARG, "{error:?}");
    }

    set_only().remove_snapshot_entry(second, writeable).unwrap();
    assert_eq!(opens(), [true, true, false]);
    assert!(absolute.exists());
}

/// As a backup does, which copies only what changed since the last one.
#[test]
fn changes_since_a_snapshot() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("incremental");
    let set = VirtualDisk::create(scratch.path("disk.vhds"))
        .size(64 * MIB)
        .flags(CreateFlags::CREATE_BACKING_STORAGE)
        .create()
        .unwrap();
    set.set_change_tracking(true).unwrap();
    let [first, second] = [1u128, 2].map(|n| Guid::from_u128(n << 64 | 7));
    fill(&set, 4 * MIB, 1);
    let read_only = TakeSnapshotFlags::empty();
    set.take_snapshot(first, read_only).unwrap();
    let since = set.change_tracking().unwrap().most_recent_id;
    fill(&set, 8 * MIB, 2);
    set.take_snapshot(second, read_only).unwrap();
    assert_ne!(set.change_tracking().unwrap().most_recent_id, since);
    fill(&set, 16 * MIB, 3);
    set.delete_snapshot(first, DeleteSnapshotFlags::PERSIST_RCT)
        .unwrap();

    let changes = set.query_changes(&since, 0..64 * MIB).unwrap();
    let changed = [4, 8, 16, 32].map(|at| covers(&changes, at * MIB..(at + 1) * MIB));
    assert_eq!(changed, [false, true, true, false], "{changes:?}");
}

#[test]
fn copies_only_the_changes() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("changes");
    let [base, child] = ["base.vhdx", "child.vhdx"].map(|name| scratch.path(name));
    fill(&dynamic_vhdx(&base, 64 * MIB), 8 * MIB, 1);
    let disk = VirtualDisk::create(&child).parent(&base).create().unwrap();
    fill(&disk, 16 * MIB, 2);
    disk.set_change_tracking(true).unwrap();
    let id = disk.change_tracking().unwrap().most_recent_id;
    fill(&disk, 24 * MIB, 3);
    drop(disk);

    // An empty disk as the parent shows what a copy has itself.
    let empty = scratch.path("empty.vhdx");
    drop(dynamic_vhdx(&empty, 64 * MIB));
    let copy = |name: &str| VirtualDisk::create(scratch.path(name)).source(&child);
    let offsets = [8 * MIB, 16 * MIB, 24 * MIB];
    let whole = copy("whole.vhdx").create().unwrap();
    assert_eq!(filled_with(&whole, offsets), [1, 2, 3]);
    let above = copy("above.vhdx").source_above(&base);
    let above = above.parent(&empty).create().unwrap();
    assert_eq!(filled_with(&above, offsets), [0, 2, 3]);
    let since = copy("since.vhdx").source_changes_since(&id);
    let since = since.parent(&empty).create().unwrap();
    assert_eq!(filled_with(&since, offsets), [0, 0, 3]);
}

#[test]
fn source_copies() {
    let scratch = Scratch::new("copy");
    let source = scratch.path("source.vhdx");
    let item = Guid::from_u128(1);
    let disk = dynamic_vhdx(&source, 32 * MIB);
    disk.set_metadata(item, b"x").unwrap();
    drop(disk);
    // A larger copy, in another format.
    let copy = VirtualDisk::create(scratch.path("copy.vhd"))
        .source_with_type(&source, StorageType::microsoft(DiskFormat::Vhdx))
        .size(64 * MIB)
        .create()
        .unwrap();
    assert_eq!(copy.size().unwrap().virtual_size, 64 * MIB);
    let copy = VirtualDisk::create(scratch.path("copy.vhdx"))
        .source(&source)
        .create()
        .unwrap();
    assert_eq!(copy.size().unwrap().virtual_size, 32 * MIB);
    println!("metadata of the copy: {:?}", copy.metadata_items());
}

/// A disk of the host is copied while it is offline, so that nothing changes it.
#[test]
fn copies_a_physical_disk() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("physical");
    let source = dynamic_vhdx(&scratch.path("source.vhdx"), 64 * MIB);
    fill(&source, 8 * MIB, 7);
    let flags = AttachFlags::NO_DRIVE_LETTER;
    source.attach().flags(flags).attach().unwrap();
    let _attached = common::Attached(&source);
    let disk = source.disk().unwrap();
    let copy = |name: &str| {
        VirtualDisk::create(scratch.path(name))
            .source(source.physical_path().unwrap())
            .flags(CreateFlags::PREVENT_WRITES_TO_SOURCE_DISK)
            .create()
    };
    println!("of a disk that is online: {:?}", copy("online.vhdx"));
    disk.set_attributes(DiskAttributes::OFFLINE).unwrap();
    let copy = copy("offline.vhdx").unwrap();
    assert_eq!(copy.size().unwrap().virtual_size, 64 * MIB);
    assert_eq!(filled_with(&copy, [8 * MIB, 16 * MIB]), [7, 0]);
}

/// Cutting off a partition has to be asked for.
#[test]
fn shrinks_below_a_partition_only_if_told_to() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("shrink");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 128 * MIB);
    with_device(&disk, |_| {
        let device = disk.disk().unwrap();
        device.initialize_gpt(None).unwrap();
        let partition = Partition::new(Partition::BASIC_DATA, MIB, 60 * MIB).unwrap();
        device.set_partitions(&[partition]).unwrap();
    });
    let smallest = disk.smallest_safe_virtual_size().unwrap();
    println!("smallest safe size: {smallest}");
    assert!((61 * MIB..64 * MIB).contains(&smallest));
    let error = disk.resize(32 * MIB, ResizeFlags::empty()).unwrap_err();
    println!("{error:?}");
    let smallest_flag = ResizeFlags::RESIZE_TO_SMALLEST_SAFE_VIRTUAL_SIZE;
    disk.resize(0, smallest_flag).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, smallest);
    let unsafe_flag = ResizeFlags::ALLOW_UNSAFE_VIRTUAL_SIZE;
    disk.resize(32 * MIB, unsafe_flag).unwrap();
    assert_eq!(disk.size().unwrap().virtual_size, 32 * MIB);
}

#[test]
fn handles_change_owner() {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};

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
