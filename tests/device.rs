// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Partitions, formats and expands the volumes of attached virtual disks.
//! These need administrator rights, which GitHub's Windows runners have;
//! run the suite elevated to include them locally.
#![cfg(windows)]

use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use virtdisk_rs::notify::{DISK_INTERFACE, DeviceNotification};
use virtdisk_rs::{
    AttachFlags, CacheMode, DependencyFlags, DependencyQuery, Disk, FormatOptions, Guid, Partition,
    ResizeFlags, VirtualDisk, Volume, VolumeExtent, all_volumes, backing_virtual_disk,
    format_volume, storage_dependencies,
};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// How long volumes get to show up.
const MINUTE: Duration = Duration::from_secs(60);

/// A temporary folder, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("virtdisk-rs-dev-{name}-{}", std::process::id()));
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

/// Detaches on drop, so a failed assertion doesn't leave the disk attached.
struct Attached<'a>(&'a VirtualDisk);

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let _ = self.0.detach();
    }
}

fn attach(disk: &VirtualDisk) -> Attached<'_> {
    disk.attach()
        .flags(AttachFlags::NO_DRIVE_LETTER)
        .attach()
        .expect("attach the disk");
    Attached(disk)
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.file_name().map(|name| name.to_ascii_lowercase())
        == b.file_name().map(|name| name.to_ascii_lowercase())
}

#[test]
fn lists_volumes() {
    let volumes = all_volumes().unwrap();
    println!("volumes: {volumes:?}");
    assert!(!volumes.is_empty());
    assert!(
        volumes
            .iter()
            .all(|volume| volume.starts_with(r"\\?\Volume{") && !volume.ends_with('\\'))
    );
}

#[test]
fn a_physical_volume_has_no_backing_file() {
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let backing = backing_virtual_disk(&windows);
    println!("backing file of {windows}: {backing:?}");
    // Hosted runners may boot from a VHD, so only the call itself must work.
    backing.unwrap();
}

#[test]
fn formats_and_expands_a_volume() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("format");
    let path = scratch.path("data.vhdx");
    let vhd = VirtualDisk::create(&path).size(GIB).create().unwrap();

    let volume_path = {
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        assert_eq!(disk.length().unwrap(), GIB);
        let formatted = disk.format("NTFS").unwrap();
        println!("formatted: {formatted:?}");

        let layout = disk.gpt_layout().unwrap();
        println!("layout: {layout:?}");
        assert_eq!(layout.disk_id, formatted.disk_id);
        let data = layout
            .partitions
            .iter()
            .find(|partition| partition.id == formatted.partition_id)
            .expect("the data partition");
        assert_eq!(data.partition_type, Partition::BASIC_DATA);
        assert!(
            layout
                .partitions
                .iter()
                .any(|p| p.partition_type == Partition::MICROSOFT_RESERVED)
        );

        assert_eq!(disk.volumes().unwrap(), vec![formatted.volume_path.clone()]);
        let volume = Volume::open(&formatted.volume_path).unwrap();
        assert_eq!(volume.length().unwrap(), data.length);
        let ntfs = volume.ntfs_info().unwrap();
        println!("NTFS: {ntfs:?}");
        assert!(ntfs.bytes_per_cluster >= ntfs.bytes_per_sector && ntfs.bytes_per_sector >= 512);
        assert!(ntfs.free_clusters > 0 && ntfs.free_clusters < ntfs.total_clusters);

        let backing = backing_virtual_disk(format!("{}\\", formatted.volume_path)).unwrap();
        println!("backing file: {backing:?}");
        assert!(backing.is_some_and(|file| same_file(&file, &path)));

        // The partition already fills the disk.
        assert!(!disk.expand_volume().unwrap());
        formatted.volume_path
    };

    vhd.resize(2 * GIB, ResizeFlags::empty()).unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    assert_eq!(disk.length().unwrap(), 2 * GIB);
    assert_eq!(
        disk.wait_for_volume(Duration::from_secs(60)).unwrap(),
        volume_path
    );
    assert!(disk.expand_volume().unwrap());
    let volume = Volume::open(&volume_path).unwrap();
    let length = volume.length().unwrap();
    println!("volume length after expanding: {length}");
    assert!(length > 3 * GIB / 2);
    let ntfs = volume.ntfs_info().unwrap();
    assert!(ntfs.total_sectors * u64::from(ntfs.bytes_per_sector) > 3 * GIB / 2);
    assert!(!disk.expand_volume().unwrap());

    // Formatting it again finds the new volume, not the old one that was in the
    // same place.
    drop(volume);
    let formatted = disk.format("NTFS").unwrap();
    assert_ne!(formatted.volume_path, volume_path);
    assert_eq!(disk.volumes().unwrap(), vec![formatted.volume_path]);
}

#[test]
fn finds_the_volume_of_each_partition() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("partitions");
    let path = scratch.path("disk.vhdx");
    let vhd = VirtualDisk::create(&path).size(GIB).create().unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    disk.set_online().unwrap();

    let disk_id = Guid::new().unwrap();
    let empty = disk.initialize_gpt(Some(disk_id)).unwrap();
    assert_eq!(empty.disk_id, disk_id);
    assert!(empty.partitions.is_empty(), "{empty:?}");
    let first = Partition {
        name: "first".into(),
        ..Partition::new(Partition::BASIC_DATA, MIB, 200 * MIB).unwrap()
    };
    let second = Partition::new(Partition::BASIC_DATA, 300 * MIB, 200 * MIB).unwrap();
    let layout = disk
        .set_partitions(&[first.clone(), second.clone()])
        .unwrap();
    println!("layout: {layout:?}");
    assert_eq!(layout.disk_id, disk_id);
    let numbered: Vec<_> = [&first, &second]
        .iter()
        .zip(1..)
        .map(|(partition, number)| Partition {
            number,
            ..(*partition).clone()
        })
        .collect();
    assert_eq!(layout.partitions, numbered);

    for (partition, label) in [(&second, "second"), (&first, "first")] {
        let volume_path = disk.wait_for_volume_on(partition, MINUTE).unwrap();
        assert_eq!(
            disk.volume_on(partition).unwrap(),
            Some(volume_path.clone())
        );
        let options = FormatOptions {
            label: label.into(),
            ..FormatOptions::new("NTFS")
        };
        format_volume(&volume_path, &options).unwrap();
        let volume = Volume::open(&volume_path).unwrap();
        let extent = VolumeExtent {
            disk_number: disk.number().unwrap(),
            offset: partition.offset,
            length: partition.length,
        };
        assert_eq!(volume.extents().unwrap(), [extent]);
    }
    assert_eq!(disk.volumes().unwrap().len(), 2);

    // Only the last partition grows.
    assert!(disk.expand_volume().unwrap());
    let layout = disk.gpt_layout().unwrap();
    println!("expanded: {layout:?}");
    assert_eq!(layout.partitions[0].length, 200 * MIB);
    assert!(layout.partitions[1].length > 700 * MIB);
    let volume_path = disk.volume_on(&second).unwrap().unwrap();
    let ntfs = Volume::open(&volume_path).unwrap().ntfs_info().unwrap();
    assert!(ntfs.total_sectors * u64::from(ntfs.bytes_per_sector) > 700 * MIB);
}

#[test]
fn finds_the_file_behind_a_differencing_disk() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("chain");
    let base = scratch.path("base.vhdx");
    {
        let vhd = VirtualDisk::create(&base).size(GIB).create().unwrap();
        let _attached = attach(&vhd);
        let formatted = vhd.disk().unwrap().format("NTFS").unwrap();
        std::fs::write(format!(r"{}\file.txt", formatted.volume_path), "x").unwrap();
    }
    let child = scratch.path("child.vhdx");
    let vhd = VirtualDisk::create(&child).parent(&base).create().unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let volume = disk.wait_for_volume(MINUTE).unwrap();

    // With a handle to the volume itself, to its root folder, and to a file.
    for path in ["", r"\", r"\file.txt"] {
        let backing = backing_virtual_disk(format!("{volume}{path}")).unwrap();
        println!("behind {path:?}: {backing:?}");
        assert!(backing.is_some_and(|file| same_file(&file, &child)));
    }
    let dependencies = storage_dependencies(
        disk.as_handle(),
        DependencyQuery::DISK_HANDLE | DependencyQuery::HOST_VOLUMES,
    )
    .unwrap();
    println!("dependencies: {dependencies:?}");
    let levels: Vec<_> = dependencies.iter().map(|d| d.ancestor_level).collect();
    assert_eq!(levels, [1, 0]);
    assert!(!dependencies[0].flags.contains(DependencyFlags::PARENT));
    assert!(dependencies[1].flags.contains(DependencyFlags::PARENT));

    // The other way round: the attached disks whose files are on a volume.
    let host = &dependencies[0].host_volume_name;
    let host = Volume::open(host).unwrap();
    let hosted = storage_dependencies(host.as_handle(), DependencyQuery::empty()).unwrap();
    println!("hosted: {hosted:?}");
    assert!(
        hosted
            .iter()
            .any(|d| same_file(Path::new(&d.dependent_volume_relative_path), &child))
    );
}

#[test]
fn attaches_one_partition_as_a_volume() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("partition");
    let path = scratch.path("disk.vhdx");
    let vhd = VirtualDisk::create(&path).size(GIB).create().unwrap();
    let partition = {
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        let formatted = disk.format("NTFS").unwrap();
        std::fs::write(format!(r"{}\file.txt", formatted.volume_path), "x").unwrap();
        disk.gpt_layout().unwrap().partitions.pop().unwrap()
    };
    let range = partition.offset..partition.offset + partition.length;
    let options = || vhd.attach();
    for options in [
        options()
            .flags(AttachFlags::NON_PNP)
            .restricted_range(range),
        options().flags(AttachFlags::NON_PNP | AttachFlags::SINGLE_PARTITION),
    ] {
        options.attach().unwrap();
        let volume = vhd.physical_path().unwrap();
        println!("volume: {}", volume.display());
        let file = volume.join("file.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        let ntfs = Volume::open(&volume).unwrap().ntfs_info().unwrap();
        let length = ntfs.total_sectors * u64::from(ntfs.bytes_per_sector);
        assert!(length <= partition.length && length > partition.length - MIB);
        let backing = backing_virtual_disk(&file).unwrap();
        assert!(backing.is_some_and(|file| same_file(&file, &path)));
        vhd.detach().unwrap();
    }
}

#[test]
fn takes_a_handle_for_overlapped_io() {
    use std::os::windows::fs::OpenOptionsExt;

    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    let scratch = Scratch::new("overlapped");
    let vhd = VirtualDisk::create(scratch.path("disk.vhdx"))
        .size(GIB)
        .create()
        .unwrap();
    let _attached = attach(&vhd);
    let device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(vhd.physical_path().unwrap())
        .unwrap();
    let disk = Disk::from_handle(device.into());
    assert_eq!(disk.length().unwrap(), GIB);
    let (disk_id, data) = disk.create_data_partition().unwrap();
    let layout = disk.gpt_layout().unwrap();
    assert_eq!(layout.disk_id, disk_id);
    assert!(layout.partitions.contains(&data));
}

#[test]
fn notifies_disk_arrival() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("notify");
    let vhd = VirtualDisk::create(scratch.path("disk.vhdx"))
        .size(GIB)
        .create()
        .unwrap();
    let (sender, events) = mpsc::channel();
    let registration = DeviceNotification::device_interfaces(DISK_INTERFACE, move |event| {
        let _ = sender.send(event);
    })
    .unwrap();
    let _attached = attach(&vhd);
    let number = vhd.disk().unwrap().number().unwrap();
    // The disks of the other tests come and go meanwhile.
    loop {
        let event = events
            .recv_timeout(Duration::from_secs(30))
            .expect("the disk arrives");
        println!("event: {event:?}");
        assert_eq!(event.class, DISK_INTERFACE);
        let of = |link: &str| Disk::open(link)?.number();
        if event.arrived && of(&event.symbolic_link).is_ok_and(|other| other == number) {
            break;
        }
    }
    drop(registration);
}

#[test]
fn attaches_with_a_cache_mode() {
    if !is_elevated() {
        println!("skipped: needs administrator rights");
        return;
    }
    let scratch = Scratch::new("cache");
    let vhd = VirtualDisk::create(scratch.path("disk.vhdx"))
        .size(GIB)
        .create()
        .unwrap();
    // These use IOCTLs Windows doesn't document, so the results are only
    // reported.
    let attached =
        vhd.attach_with_cache_mode(AttachFlags::NO_DRIVE_LETTER, CacheMode::DISABLE_FLUSHING);
    println!("attach with a cache mode: {attached:?}");
    if attached.is_ok() {
        let _attached = Attached(&vhd);
        println!("physical path: {:?}", vhd.physical_path());
        println!(
            "set cache mode: {:?}",
            vhd.set_cache_mode(CacheMode::CACHE_METADATA)
        );
    }
}
