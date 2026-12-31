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

use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use virtdisk_rs::{
    AccessMask, AttachFlags, CompactFlags, CreateFlags, DependencyQuery, DiskFormat, Guid, Merge,
    MirrorFlags, Operation, ProviderSubtype, ResizeFlags, ScsiData, StorageType, VirtualDisk,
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
fn wait_for_copy(operation: &mut Operation<'_>) {
    for _ in 0..600 {
        let progress = operation.progress().unwrap();
        println!("{progress:?}");
        if progress.total != 0 && progress.current == progress.total {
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
fn a_cancelled_operation_keeps_its_result() {
    let scratch = Scratch::new("cancel");
    let disk = dynamic_vhdx(&scratch.path("disk.vhdx"), 64 * MIB);
    // A mirror runs until it's told to stop.
    let mut mirror = disk
        .mirror(scratch.path("mirror.vhdx"), MirrorFlags::empty())
        .unwrap();
    assert!(!mirror.wait_timeout(Duration::from_millis(200)).unwrap());
    assert!(!mirror.is_finished());
    mirror.cancel().unwrap();
    for _ in 0..2 {
        let error = mirror.wait_timeout(Duration::from_secs(60)).unwrap_err();
        assert_eq!(error.code(), codes::ERROR_OPERATION_ABORTED, "{error:?}");
    }
    assert!(mirror.is_finished());
    // There's nothing left to cancel, which isn't an error.
    mirror.cancel().unwrap();
    let error = mirror.wait().unwrap_err();
    assert_eq!(error.code(), codes::ERROR_OPERATION_ABORTED, "{error:?}");
    // The disk still uses its own file.
    assert_eq!(disk.size().unwrap().virtual_size, 64 * MIB);
}

#[test]
fn operations_are_sent_between_threads() {
    fn check<T: Send + Sync>() {}
    check::<Operation<'_>>();
    check::<Operation<'static, VirtualDisk>>();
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
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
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
    // The path of the temporary folder can be written in other ways.
    let folder = scratch.0.file_name().unwrap();
    let is_ours = |file: &PathBuf| file.ends_with(Path::new(folder).join("disk.vhdx"));
    assert!(attached.iter().any(is_ours), "{attached:?}");

    let file = std::fs::File::open(&physical).unwrap();
    use std::os::windows::io::AsHandle;
    let dependencies = storage_dependencies(
        file.as_handle(),
        DependencyQuery::DISK_HANDLE | DependencyQuery::HOST_VOLUMES,
    )
    .unwrap();
    println!("dependencies: {dependencies:?}");
    assert_eq!(dependencies.len(), 1);
    assert_eq!(
        dependencies[0].storage_type,
        StorageType::microsoft(DiskFormat::Vhdx)
    );
    drop(file);

    // INQUIRY, 36 bytes of standard data.
    const SRB_FLAGS_DATA_IN: u32 = 0x40;
    let mut data = [0u8; 36];
    let mut sense = [0u8; 18];
    let inquiry = disk.raw_scsi(
        &[0x12, 0, 0, 0, 36, 0],
        ScsiData::In(&mut data),
        &mut sense,
        SRB_FLAGS_DATA_IN,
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
fn a_range_of_a_disk_is_attached() {
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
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
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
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
    let mut operation = disk.fork(&forked, false).unwrap();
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
    set.take_snapshot(first, false).unwrap();
    set.take_snapshot(second, false).unwrap();
    // Back to the first one, with what came after it kept.
    set.apply_snapshot(first, Some(kept), false).unwrap();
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
    set.delete_snapshot(second, false).unwrap();
    assert_eq!(opens(second), [false, false]);
    // One that the current state builds on can't be written to any more.
    set.apply_snapshot(kept, None, true).unwrap();
    assert_eq!(opens(kept), [true, false]);
    set.apply_snapshot(kept, None, false).unwrap();
}

/// As a backup does, which copies only what changed since the last one.
#[test]
fn changes_since_a_snapshot() {
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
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
    set.take_snapshot(first, false).unwrap();
    let since = set.change_tracking().unwrap().most_recent_id;
    fill(&set, 8 * MIB, 2);
    set.take_snapshot(second, false).unwrap();
    assert_ne!(set.change_tracking().unwrap().most_recent_id, since);
    fill(&set, 16 * MIB, 3);
    set.delete_snapshot(first, true).unwrap();

    let changes = set.query_changes(&since, 0..64 * MIB).unwrap();
    let changed = [4, 8, 16, 32].map(|at| covers(&changes, at * MIB..(at + 1) * MIB));
    assert_eq!(changed, [false, true, true, false], "{changes:?}");
}

#[test]
fn copies_only_the_changes() {
    if !is_elevated() {
        println!("skipped: attaching needs administrator rights");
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
