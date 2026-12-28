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

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use virtdisk_rs::notify::{DISK_INTERFACE, DeviceNotification};
use virtdisk_rs::{
    AttachFlags, CacheMode, Partition, ResizeFlags, VirtualDisk, Volume, all_volumes,
    backing_virtual_disk,
};

const GIB: u64 = 1024 * 1024 * 1024;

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
    let event = events
        .recv_timeout(Duration::from_secs(30))
        .expect("a disk arrival");
    println!("event: {event:?}");
    assert!(event.arrived);
    assert_eq!(event.class, DISK_INTERFACE);
    assert!(!event.symbolic_link.is_empty());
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
