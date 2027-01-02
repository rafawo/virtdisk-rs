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

mod common;

use std::io::Write;
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{Attached, CompletionPort, GIB, MIB, MINUTE, Scratch, attach, is_admin, same_file};
use virtdisk_rs::notify::{DISK_INTERFACE, DeviceNotification};
use virtdisk_rs::{
    AttachFlags, CacheMode, DependencyFlags, DependencyQuery, Disk, DiskAttributes, FormatOptions,
    Guid, Partition, PartitionAttributes, ResizeFlags, SecurityDescriptor, VirtualDisk, Volume,
    all_volumes, backing_virtual_disk, codes, format_volume, storage_dependencies,
};
use winutils_rs::sync::Event;

/// A new virtual disk of `size` bytes, which nothing has attached yet.
fn new_disk(path: &Path, size: u64) -> VirtualDisk {
    VirtualDisk::create(path).size(size).create().unwrap()
}

/// The file system of a volume, and the volume's label.
fn file_system(volume: &Path) -> (String, String) {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;

    // Windows wants the root folder here.
    let root = winutils_rs::wide::argument(volume).unwrap();
    let (mut name, mut label) = ([0u16; 64], [0u16; 64]);
    // SAFETY: the path is NUL-terminated, and each buffer is as long as said.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    assert_ne!(ok, 0, "{volume:?}: {}", std::io::Error::last_os_error());
    let [name, label] = [name, label].map(|text| winutils_rs::wide::from_wide_lossy(&text));
    (name, label)
}

/// Ends the use of a volume's file system, until somebody opens the volume again.
fn dismount(volume: &Volume) {
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_DISMOUNT_VOLUME;

    let null = core::ptr::null_mut();
    // SAFETY: the handle is open, and the control code takes no buffers.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_DISMOUNT_VOLUME,
            null,
            0,
            null,
            0,
            &mut 0,
            core::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
}

/// Who can do what with a device, as SDDL.
fn access_list(device: BorrowedHandle<'_>) -> String {
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetKernelObjectSecurity};

    let mut buffer = vec![0u8; 4096];
    let mut used = 0;
    // SAFETY: the handle is open, and the buffer as long as said.
    let ok = unsafe {
        GetKernelObjectSecurity(
            device.as_raw_handle(),
            DACL_SECURITY_INFORMATION,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut used,
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    let descriptor = SecurityDescriptor::from_bytes(&buffer[..used as usize]).unwrap();
    descriptor.to_sddl().unwrap()
}

#[test]
fn lists_volumes() {
    let volumes = all_volumes().unwrap();
    println!("volumes: {volumes:?}");
    assert!(!volumes.is_empty());
    for volume in &volumes {
        let volume = volume.to_str().unwrap();
        assert!(volume.starts_with(r"\\?\Volume{") && volume.ends_with(r"}\"));
    }
}

#[test]
fn a_physical_volume_has_no_backing_file() {
    let windows = std::env::var("SystemRoot").unwrap();
    let backing = backing_virtual_disk(&windows).unwrap();
    println!("backing file of {windows}: {backing:?}");
    // Other computers can boot from a virtual disk.
    if std::env::var_os("CI").is_some() {
        assert_eq!(backing, None);
    }
}

#[test]
fn formats_and_expands_a_volume() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("format");
    let path = scratch.path("data.vhdx");
    let vhd = new_disk(&path, GIB);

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
        assert_eq!(data.attributes, PartitionAttributes::NO_DRIVE_LETTER);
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

        let backing = backing_virtual_disk(&formatted.volume_path).unwrap();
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
    assert_eq!(disk.bring_volume_online(MINUTE).unwrap(), volume_path);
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
    // The old one can still show up for a moment.
    assert!(disk.volumes().unwrap().contains(&formatted.volume_path));
    assert_eq!(file_system(&formatted.volume_path).0, "NTFS");
}

#[test]
fn finds_the_volume_of_each_partition() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("partitions");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();

    let disk_id = Guid::new().unwrap();
    let empty = disk.initialize_gpt(Some(disk_id)).unwrap();
    assert_eq!(empty.disk_id, disk_id);
    assert!(empty.partitions.is_empty(), "{empty:?}");
    let mut first = Partition::new(Partition::BASIC_DATA, MIB, 200 * MIB).unwrap();
    first.name = "first".into();
    let second = Partition::new(Partition::BASIC_DATA, 300 * MIB, 200 * MIB).unwrap();
    let layout = disk
        .set_partitions(&[first.clone(), second.clone()])
        .unwrap();
    println!("layout: {layout:?}");
    assert_eq!(layout.disk_id, disk_id);
    let mut numbered = [first.clone(), second.clone()];
    (numbered[0].number, numbered[1].number) = (1, 2);
    assert_eq!(layout.partitions, numbered);

    for (partition, label) in [(&second, "second"), (&first, "first")] {
        let volume_path = disk.wait_for_volume_on(partition, MINUTE).unwrap();
        assert_eq!(
            disk.volume_on(partition).unwrap(),
            Some(volume_path.clone())
        );
        let options = FormatOptions::new("NTFS").label(label).force(true);
        format_volume(&volume_path, &options).unwrap();
        assert_eq!(file_system(&volume_path), ("NTFS".into(), label.into()));
        let extents = Volume::open(&volume_path).unwrap().extents().unwrap();
        let [extent] = extents.as_slice() else {
            panic!("{extents:?}");
        };
        assert_eq!(extent.disk_number, disk.number().unwrap());
        assert_eq!(extent.offset, partition.offset);
        assert_eq!(extent.length, partition.length);
    }
    assert_eq!(disk.volumes().unwrap().len(), 2);

    // The first one grows into the gap behind it, and only by as much as said.
    disk.grow_partition(&first, 50 * MIB).unwrap();
    let layout = disk.gpt_layout().unwrap();
    assert_eq!(layout.partitions[0].length, 250 * MIB);
    let first_volume = disk.volume_on(&first).unwrap().unwrap();
    let size = || {
        let ntfs = Volume::open(&first_volume).unwrap().ntfs_info().unwrap();
        ntfs.total_sectors * u64::from(ntfs.bytes_per_sector)
    };
    assert!(size() < 200 * MIB);
    assert!(disk.expand_volume_on(&first).unwrap());
    assert!(size() > 290 * MIB, "{}", size());
    assert!(!disk.expand_volume_on(&first).unwrap());

    // Without a partition, it's the last one.
    assert!(disk.expand_volume().unwrap());
    let layout = disk.gpt_layout().unwrap();
    println!("expanded: {layout:?}");
    assert_eq!(layout.partitions[0].length, 299 * MIB);
    assert!(layout.partitions[1].length > 700 * MIB);
    let volume_path = disk.volume_on(&second).unwrap().unwrap();
    let ntfs = Volume::open(&volume_path).unwrap().ntfs_info().unwrap();
    assert!(ntfs.total_sectors * u64::from(ntfs.bytes_per_sector) > 700 * MIB);
}

#[test]
fn finds_the_file_behind_a_differencing_disk() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("chain");
    let base = scratch.path("base.vhdx");
    {
        let vhd = new_disk(&base, GIB);
        let _attached = attach(&vhd);
        let formatted = vhd.disk().unwrap().format("NTFS").unwrap();
        std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
    }
    let child = scratch.path("child.vhdx");
    let vhd = VirtualDisk::create(&child).parent(&base).create().unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let volume = disk.bring_volume_online(MINUTE).unwrap();

    let device = volume.to_str().unwrap().trim_end_matches('\\');
    for path in [device.as_ref(), volume.as_path(), &volume.join("file.txt")] {
        let backing = backing_virtual_disk(path).unwrap();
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
            .any(|d| same_file(&d.dependent_volume_relative_path, &child))
    );
}

#[test]
fn attaches_one_partition_as_a_volume() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("partition");
    let path = scratch.path("disk.vhdx");
    let vhd = new_disk(&path, GIB);
    let partition = {
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        let formatted = disk.format("NTFS").unwrap();
        std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
        disk.gpt_layout().unwrap().partitions.pop().unwrap()
    };
    let range = partition.offset..partition.offset + partition.length;
    let options = |flags| vhd.attach().flags(AttachFlags::NON_PNP | flags);
    let registered = AttachFlags::REGISTER_VOLUME;
    for (options, is_registered) in [
        (options(AttachFlags::empty()).restricted_range(range), false),
        (options(AttachFlags::SINGLE_PARTITION), false),
        (options(AttachFlags::SINGLE_PARTITION | registered), true),
    ] {
        options.attach().unwrap();
        let _attached = Attached(&vhd);
        let volume = vhd.physical_path().unwrap();
        println!("volume: {}", volume.display());
        // It has the same ID if it's one of the system's volumes.
        let (_, id) = volume.to_str().unwrap().split_once('{').unwrap();
        let path_of_volume = PathBuf::from(format!(r"\\?\Volume{{{id}\"));
        let is_found = || all_volumes().unwrap().contains(&path_of_volume);
        if is_registered {
            let start = Instant::now();
            while !is_found() && start.elapsed() < MINUTE {
                std::thread::sleep(Duration::from_millis(50));
            }
            let text = std::fs::read_to_string(path_of_volume.join("file.txt"));
            assert_eq!(text.unwrap(), "x");
        }
        assert_eq!(is_found(), is_registered);
        let file = volume.join("file.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        let ntfs = Volume::open(&volume).unwrap().ntfs_info().unwrap();
        let length = ntfs.total_sectors * u64::from(ntfs.bytes_per_sector);
        assert!(length <= partition.length && length > partition.length - MIB);
        let backing = backing_virtual_disk(&file).unwrap();
        assert!(backing.is_some_and(|file| same_file(&file, &path)));
        vhd.detach().unwrap();
        assert!(!is_found());
    }
}

#[test]
fn takes_a_handle_for_overlapped_io() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_LENGTH_INFO;

    if !is_admin() {
        return;
    }
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    let scratch = Scratch::new("overlapped");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(vhd.physical_path().unwrap())
        .unwrap();
    let disk = Disk::from_handle(device.into());
    let port = CompletionPort::new(disk.as_handle());
    assert_eq!(disk.length().unwrap(), GIB);
    let (disk_id, data) = disk.create_data_partition().unwrap();
    let layout = disk.gpt_layout().unwrap();
    assert_eq!(layout.disk_id, disk_id);
    assert!(layout.partitions.contains(&data));

    // The caller's port only gets the calls that the caller makes.
    assert!(!port.got_one());
    let event = Event::new(true, false).unwrap();
    let mut call = OVERLAPPED {
        hEvent: event.as_handle().as_raw_handle(),
        ..Default::default()
    };
    let (mut length, mut returned) = (0u64, 0);
    // SAFETY: the handle and the event are open, and the results stay where they
    // are until the call is done.
    unsafe {
        DeviceIoControl(
            disk.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            core::ptr::null(),
            0,
            (&raw mut length).cast(),
            size_of_val(&length) as u32,
            core::ptr::null_mut(),
            &mut call,
        );
        GetOverlappedResult(disk.as_raw_handle(), &call, &mut returned, 1);
    }
    assert_eq!(length, GIB);
    assert!(port.got_one());
}

#[test]
fn notifies_disk_arrival() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("notify");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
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
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("cache");
    let path = scratch.path("disk.vhdx");
    let vhd = new_disk(&path, GIB);
    let options = vhd.attach().flags(AttachFlags::NO_DRIVE_LETTER);
    options
        .cache_mode(CacheMode::DISABLE_FLUSHING)
        .attach()
        .unwrap();
    let volume = {
        let _attached = Attached(&vhd);
        let formatted = vhd.disk().unwrap().format("NTFS").unwrap();
        std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
        vhd.set_cache_mode(CacheMode::CACHE_METADATA).unwrap();
        formatted.volume_path
    };
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    assert_eq!(disk.bring_volume_online(MINUTE).unwrap(), volume);
    let file = volume.join("file.txt");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "x");
}

/// What `AttachOptions` has besides the flags works in both ways to attach.
#[test]
fn attaches_with_security_and_a_range() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("security");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    {
        let _attached = attach(&vhd);
        vhd.disk().unwrap().format("NTFS").unwrap();
    }
    // Nobody has the last one.
    let sddl = "O:BAG:BAD:P(A;;GA;;;BA)(A;;GA;;;SY)(A;;GR;;;S-1-5-21-1-2-3-4)";
    let security = SecurityDescriptor::from_sddl(sddl).unwrap();
    for cache_mode in [None, Some(CacheMode::CACHE_METADATA)] {
        println!("cache mode: {cache_mode:?}");
        let attach = |range: bool, secure: bool| {
            let mut options = vhd.attach().flags(AttachFlags::NO_DRIVE_LETTER);
            if let Some(cache_mode) = cache_mode {
                options = options.cache_mode(cache_mode);
            }
            if range {
                let flags = AttachFlags::NO_DRIVE_LETTER | AttachFlags::NON_PNP;
                options = options.flags(flags).restricted_range(8 * MIB..40 * MIB);
            }
            if secure {
                options = options.security_descriptor(&security);
            }
            options.attach().unwrap();
            Attached(&vhd)
        };
        for secure in [false, true] {
            let _attached = attach(false, secure);
            let disk = vhd.disk().unwrap();
            assert_eq!(disk.length().unwrap(), GIB);
            let volume = disk.bring_volume_online(MINUTE).unwrap();
            // A new volume has Windows' own list for a moment.
            let has_ours = || {
                let volume = Volume::open_read_only(&volume).unwrap();
                let list = access_list(volume.as_handle());
                println!("access list: {list}");
                list.contains("S-1-5-21-1-2-3-4")
            };
            assert!(eventually(|| has_ours() == secure));
        }
        let _attached = attach(true, false);
        assert_eq!(vhd.disk().unwrap().length().unwrap(), 32 * MIB);
    }
}

#[test]
fn takes_a_disk_offline() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("offline");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    // It has no volume yet. Looking for one also takes it offline for a moment.
    let goes_offline = || {
        let looked = AtomicBool::new(false);
        let (error, was_offline) = std::thread::scope(|scope| {
            let watching = scope.spawn(|| {
                let disk = vhd.disk().unwrap();
                let is_offline = || disk.attributes().unwrap() == DiskAttributes::OFFLINE;
                let mut was_offline = false;
                while !looked.load(Ordering::Relaxed) {
                    was_offline |= is_offline();
                }
                was_offline
            });
            let error = disk.bring_volume_online(Duration::from_secs(3));
            looked.store(true, Ordering::Relaxed);
            (error.unwrap_err(), watching.join().unwrap())
        });
        assert_eq!(error.code(), codes::ERROR_TIMEOUT);
        assert!(!error.detail().unwrap().contains("offline"), "{error:?}");
        assert_eq!(disk.attributes().unwrap(), DiskAttributes::empty());
        was_offline
    };
    // On a busy machine, the moment can be too short to see.
    assert!((0..5).any(|_| goes_offline()));
    let formatted = disk.format("NTFS").unwrap();
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::empty());

    disk.set_attributes(DiskAttributes::OFFLINE).unwrap();
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::OFFLINE);
    // Waiting for a volume doesn't change the disk.
    let error = disk.wait_for_volume(Duration::from_secs(8)).unwrap_err();
    println!("{error}");
    assert_eq!(error.code(), codes::ERROR_TIMEOUT);
    assert!(error.detail().unwrap().contains("offline"), "{error:?}");
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::OFFLINE);
    assert_eq!(
        disk.bring_volume_online(MINUTE).unwrap(),
        formatted.volume_path
    );
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::empty());

    // A read-only disk has its volumes, but refuses a new layout.
    disk.set_attributes(DiskAttributes::READ_ONLY).unwrap();
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::READ_ONLY);
    let partitions = disk.gpt_layout().unwrap().partitions;
    let error = disk.set_partitions(&partitions).unwrap_err();
    assert_eq!(error.code(), codes::ERROR_WRITE_PROTECT, "{error:?}");

    // To format a disk, it can be in any state.
    let both = DiskAttributes::OFFLINE | DiskAttributes::READ_ONLY;
    disk.set_attributes(both).unwrap();
    let formatted = disk.format("NTFS").unwrap();
    assert_eq!(disk.attributes().unwrap(), DiskAttributes::empty());
    std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
}

/// They have the same IDs, but the volume of the second one gets another path.
#[test]
fn attaches_two_copies_of_a_disk() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("copies");
    let [path, copy] = ["disk.vhdx", "copy.vhdx"].map(|name| scratch.path(name));
    let vhd = new_disk(&path, GIB);
    let formatted = {
        let _attached = attach(&vhd);
        let formatted = vhd.disk().unwrap().format("NTFS").unwrap();
        std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
        formatted
    };
    drop(vhd);
    std::fs::copy(&path, &copy).unwrap();
    let [vhd, copy] = [path, copy].map(|path| VirtualDisk::open(path).open().unwrap());
    let _attached = attach(&vhd);
    let volume = vhd.disk().unwrap().bring_volume_online(MINUTE).unwrap();
    assert_eq!(volume, formatted.volume_path);

    let _attached = attach(&copy);
    let disk = copy.disk().unwrap();
    let volume = disk.bring_volume_online(MINUTE).unwrap();
    assert_ne!(volume, formatted.volume_path);
    let file = volume.join("file.txt");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "x");
    for vhd in [&vhd, &copy] {
        let disk = vhd.disk().unwrap();
        assert_eq!(disk.attributes().unwrap(), DiskAttributes::empty());
        assert_eq!(disk.gpt_layout().unwrap().disk_id, formatted.disk_id);
    }
}

#[test]
fn attaches_read_only() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("read-only");
    let path = scratch.path("disk.vhdx");
    let vhd = new_disk(&path, GIB);
    let formatted = {
        let _attached = attach(&vhd);
        let formatted = vhd.disk().unwrap().format("NTFS").unwrap();
        std::fs::write(formatted.volume_path.join("file.txt"), "x").unwrap();
        formatted
    };
    drop(vhd);
    let vhd = VirtualDisk::open(&path).read_only(true).open().unwrap();
    let flags = AttachFlags::READ_ONLY | AttachFlags::NO_DRIVE_LETTER;
    vhd.attach().flags(flags).attach().unwrap();
    let _attached = Attached(&vhd);
    let disk = Disk::open_read_only(vhd.physical_path().unwrap()).unwrap();
    println!("attributes: {:?}", disk.attributes());
    let volume = disk.wait_for_volume(MINUTE).unwrap();
    assert_eq!(volume, formatted.volume_path);
    println!("open to write: {:?}", vhd.disk());
    println!("open the volume to write: {:?}", Volume::open(&volume));
    println!("online: {:?}", disk.bring_volume_online(MINUTE));
    let file = volume.join("file.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    let error = std::fs::write(&file, "y").unwrap_err();
    println!("writing a file: {error}");
    assert_eq!(disk.gpt_layout().unwrap().disk_id, formatted.disk_id);
    let ntfs = Volume::open_read_only(&volume).unwrap().ntfs_info();
    assert!(ntfs.unwrap().total_clusters > 0);
}

#[test]
fn formats_with_every_file_system() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("file-systems");
    for (name, size, cluster_size) in [
        ("NTFS", GIB, 65536),
        ("ReFS", 10 * GIB, 65536),
        ("FAT32", GIB, 8192),
        ("exFAT", GIB, 32768),
    ] {
        let vhd = new_disk(&scratch.path(&format!("{name}.vhdx")), size);
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        let options = FormatOptions::new(name)
            .label("DATA")
            .cluster_size(cluster_size);
        let volume = disk.format_with(&options).unwrap().volume_path;
        assert_eq!(file_system(&volume), (name.into(), "DATA".into()));
        let file = volume.join("file.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        let ntfs = Volume::open(&volume).unwrap().ntfs_info();
        println!("{name}: {ntfs:?}");
        assert_eq!(ntfs.is_ok(), name == "NTFS");
    }
}

/// What NTFS has turned off on a volume, as `PERSISTENT_VOLUME_STATE_*` flags.
fn volume_state(volume: &Path) -> u32 {
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_FS_PERSISTENT_VOLUME_INFORMATION, FSCTL_QUERY_PERSISTENT_VOLUME_STATE,
    };

    let volume = Volume::open_read_only(volume).unwrap();
    let mut state = FILE_FS_PERSISTENT_VOLUME_INFORMATION {
        FlagMask: u32::MAX,
        Version: 1,
        ..Default::default()
    };
    let size = size_of_val(&state) as u32;
    let mut returned = 0;
    // SAFETY: the FSCTL takes this structure and returns one, and a volume's
    // handle waits for the answer.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_handle().as_raw_handle(),
            FSCTL_QUERY_PERSISTENT_VOLUME_STATE,
            (&raw const state).cast(),
            size,
            (&raw mut state).cast(),
            size,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    state.VolumeFlags
}

/// NTFS has short names and transactions if they're asked for, and only then.
#[test]
fn formats_with_short_names_and_transactions() {
    use windows_sys::Win32::System::Ioctl::PERSISTENT_VOLUME_STATE_TXF_DISABLED;

    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("short-names");
    for (short_names, transactions) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let name = format!("{short_names}-{transactions}.vhdx");
        let vhd = new_disk(&scratch.path(&name), 256 * MIB);
        let _attached = attach(&vhd);
        let options = FormatOptions::new("NTFS")
            .short_names(short_names)
            .transactions(transactions);
        let formatted = vhd.disk().unwrap().format_with(&options).unwrap();
        let volume = formatted.volume_path;
        std::fs::write(volume.join("a long name.with a long end"), "x").unwrap();
        assert_eq!(volume.join("ALONGN~1.WIT").exists(), short_names);
        let state = volume_state(&volume);
        println!("{options:?}: {state:#x}");
        let off = state & PERSISTENT_VOLUME_STATE_TXF_DISABLED != 0;
        assert_eq!(off, !transactions);
    }
}

/// Windows Server 2025 doesn't do this for NTFS on a virtual disk.
#[test]
fn formats_without_a_quick_format() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("full-format");
    let vhd = new_disk(&scratch.path("disk.vhdx"), 256 * MIB);
    let _attached = attach(&vhd);
    let options = FormatOptions::new("FAT32").quick(false);
    let formatted = vhd.disk().unwrap().format_with(&options).unwrap();
    assert_eq!(file_system(&formatted.volume_path).0, "FAT32");
}

/// Whether `done` is true within a few seconds.
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("after {:?}", start.elapsed());
    true
}

/// A new volume, which isn't formatted yet, and offline if automount is off.
fn unformatted_volume(disk: &Disk, length: u64) -> PathBuf {
    disk.initialize_gpt(None).unwrap();
    let partition = Partition::new(Partition::BASIC_DATA, MIB, length).unwrap();
    disk.set_partitions(std::slice::from_ref(&partition))
        .unwrap();
    disk.wait_for_volume_on(&partition, MINUTE).unwrap()
}

/// Windows formats a volume without a label that doesn't fit, and doesn't say
/// so.
#[test]
fn labels_of_a_volume() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("labels");
    let vhd = new_disk(&scratch.path("disk.vhdx"), 10 * GIB);
    let _attached = attach(&vhd);
    let volume = unformatted_volume(&vhd.disk().unwrap(), 9 * GIB);
    let file = volume.join("file.txt");
    let long = r#""*+,./:;<=>?[\]|äé中😀 up to 32ß€"#;
    for (name, label, refused) in [
        ("NTFS", long, ["\u{1f}"; 2]),
        ("ReFS", long, ["\t"; 2]),
        ("exFAT", " äß€ 中中😀-~", ["a:b", "|"]),
        ("FAT32", " A!B#C$D_1~", ["a.b", "ä"]),
    ] {
        let format = |label: &str| {
            let options = FormatOptions::new(name).label(label).force(true);
            format_volume(&volume, &options)
        };
        format(label).unwrap();
        assert_eq!(file_system(&volume), (name.into(), label.into()));
        std::fs::write(&file, "x").unwrap();
        for label in [&format!("{label}x"), refused[0], refused[1]] {
            let error = format(label).unwrap_err();
            println!("{error}");
            assert_eq!(error.code(), codes::ERROR_INVALID_PARAMETER);
            assert!(error.detail().unwrap().contains("label"), "{error:?}");
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    }
}

#[test]
fn says_why_a_format_fails() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("format-errors");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let volume = unformatted_volume(&disk, 20 * MIB);
    let fat = || FormatOptions::new("FAT32").force(true);
    let ntfs = || FormatOptions::new("NTFS").force(true);
    for (options, code, reason) in [
        (fat(), codes::ERROR_INVALID_PARAMETER, "small"),
        (
            ntfs().cluster_size(3000),
            codes::ERROR_INVALID_PARAMETER,
            "cluster size",
        ),
        (
            FormatOptions::new("XYZ").force(true),
            codes::ERROR_INVALID_PARAMETER,
            "file system",
        ),
    ] {
        let error = format_volume(&volume, &options).unwrap_err();
        println!("{options:?}: {error:?}");
        assert_eq!(error.code(), code, "{error:?}");
        assert!(error.detail().unwrap().contains(reason), "{error:?}");
    }
    let missing = r"\\?\Volume{00000000-0000-0000-0000-000000000001}";
    let error = format_volume(missing, &ntfs().attempts(1)).unwrap_err();
    println!("a volume that doesn't exist: {error:?}");
    assert_eq!(error.code(), codes::ERROR_FILE_NOT_FOUND, "{error:?}");

    // A file that is open keeps the volume from being formatted.
    format_volume(&volume, &ntfs()).unwrap();
    let file = volume.join("file.txt");
    let open = std::fs::File::create(&file).unwrap();
    let error = format_volume(&volume, &FormatOptions::new("NTFS").attempts(1)).unwrap_err();
    println!("a volume in use: {error:?}");
    assert_eq!(error.code(), codes::ERROR_SHARING_VIOLATION, "{error:?}");
    assert!(file.exists());
    format_volume(&volume, &ntfs()).unwrap();
    assert!(!file.exists());
    drop(open);
}

/// With sectors of 4096 bytes, NTFS has clusters of one sector.
#[test]
fn expands_a_volume_with_large_sectors() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("sectors");
    let options = VirtualDisk::create(scratch.path("disk.vhdx")).size(GIB);
    let vhd = options.sector_size(4096).create().unwrap();
    assert_eq!(vhd.size().unwrap().sector_size, 4096);
    let volume = {
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        let volume = disk.format("NTFS").unwrap().volume_path;
        let ntfs = Volume::open(&volume).unwrap().ntfs_info().unwrap();
        println!("{ntfs:?}");
        assert_eq!(
            (ntfs.bytes_per_sector, ntfs.bytes_per_cluster),
            (4096, 4096)
        );
        assert!(!disk.expand_volume().unwrap());
        volume
    };
    vhd.resize(2 * GIB, ResizeFlags::empty()).unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    assert!(disk.expand_volume().unwrap());
    let ntfs = Volume::open(&volume).unwrap().ntfs_info().unwrap();
    assert!(ntfs.total_sectors * 4096 > 3 * GIB / 2);
    assert!(!disk.expand_volume().unwrap());
}

/// An attached disk can grow while its files are in use.
#[test]
fn expands_an_attached_disk() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("online");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let volume = disk.format("NTFS").unwrap().volume_path;
    let _open = std::fs::File::create(volume.join("file.txt")).unwrap();
    vhd.resize(2 * GIB, ResizeFlags::empty()).unwrap();
    assert_eq!(vhd.size().unwrap().virtual_size, 2 * GIB);
    assert!(disk.expand_volume().unwrap());
    assert_eq!(disk.length().unwrap(), 2 * GIB);
    assert!(Volume::open(&volume).unwrap().length().unwrap() > 3 * GIB / 2);
}

/// Only NTFS grows, and for the others nothing changes.
#[test]
fn expanding_another_file_system_changes_nothing() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("expand-fat");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let before = {
        let _attached = attach(&vhd);
        let disk = vhd.disk().unwrap();
        disk.format("FAT32").unwrap();
        disk.gpt_layout().unwrap().partitions
    };
    vhd.resize(2 * GIB, ResizeFlags::empty()).unwrap();
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let error = disk.expand_volume().unwrap_err();
    println!("{error:?}");
    assert_eq!(disk.gpt_layout().unwrap().partitions, before);
    // The partition itself can.
    let data = before.last().unwrap();
    disk.grow_partition(data, 512 * MIB).unwrap();
    let after = disk.gpt_layout().unwrap().partitions;
    assert_eq!(after.last().unwrap().length, data.length + 512 * MIB);
}

#[test]
fn a_disk_that_is_too_small_keeps_its_partitions() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("small");
    let vhd = new_disk(&scratch.path("disk.vhdx"), 100 * MIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    unformatted_volume(&disk, 50 * MIB);
    let before = disk.gpt_layout().unwrap();
    let error = disk.format("NTFS").unwrap_err();
    assert_eq!(error.code(), codes::E_INVALIDARG, "{error:?}");
    assert_eq!(disk.gpt_layout().unwrap(), before);
}

#[test]
fn takes_a_volume_offline() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("volume-offline");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let path = vhd.disk().unwrap().format("NTFS").unwrap().volume_path;
    let file = path.join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let online = || Volume::open(&path).unwrap().is_online().unwrap();
    assert!(online());
    Volume::open(&path).unwrap().set_offline().unwrap();
    assert!(!online());
    // It's still mounted.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    Volume::open(&path).unwrap().set_online().unwrap();
    assert!(online());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
}

/// Who opens a volume while it's offline, such as a virus scanner, gets it without
/// its file system, and keeps it that way for everybody.
#[test]
fn brings_a_volume_online_that_others_have_open() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("volume-open");
    let vhd = new_disk(&scratch.path("disk.vhdx"), GIB);
    let _attached = attach(&vhd);
    let disk = vhd.disk().unwrap();
    let path = disk.format("NTFS").unwrap().volume_path;
    let file = path.join("file.txt");
    let mut created = std::fs::File::create(&file).unwrap();
    created.write_all(b"x").unwrap();
    // Nothing can be written back any more once the volume is offline.
    created.sync_all().unwrap();
    drop(created);
    for at_once in [false, true] {
        // As a new volume is without automount.
        let volume = Volume::open(&path).unwrap();
        volume.set_offline().unwrap();
        dismount(&volume);
        drop(volume);
        let other = Volume::open_read_only(&path).unwrap();
        let error = std::fs::read_to_string(&file).unwrap_err();
        println!("while it's offline: {error}");
        let volume = Volume::open(&path).unwrap();
        assert!(!volume.is_online().unwrap());
        match at_once {
            true => assert_eq!(disk.bring_volume_online(MINUTE).unwrap(), path),
            false => volume.set_online().unwrap(),
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        assert_eq!(file_system(&path).0, "NTFS");
        for volume in [other, volume] {
            let (online, ntfs) = (volume.is_online(), volume.ntfs_info());
            println!("a handle from before: online: {online:?}, {ntfs:?}");
        }
        assert!(Volume::open(&path).unwrap().ntfs_info().is_ok());
    }
    // One with a file system keeps it, and files that are open can still be used.
    let open = std::fs::File::open(&file).unwrap();
    let volume = Volume::open(&path).unwrap();
    volume.set_offline().unwrap();
    volume.set_online().unwrap();
    assert_eq!(open.seek_read(&mut [0; 8], 0).unwrap(), 1);
}

/// A file on a share is found too. Windows gives its volume if the share is on
/// this computer, but only the path on the share to a handle without any rights
/// to the volume's device.
#[test]
fn finds_the_file_on_a_share() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("share");
    let local = scratch.path("disk.vhdx").canonicalize();
    drop(new_disk(&scratch.path("disk.vhdx"), GIB));
    let local = local.or_else(|_| scratch.path("disk.vhdx").canonicalize());
    let local = local.unwrap().to_string_lossy().replace(r"\\?\", "");
    let share = PathBuf::from(format!(r"\\localhost\{}", local.replacen(':', "$", 1)));
    println!("opening {}", share.display());
    let vhd = VirtualDisk::open(&share).open().unwrap();
    let _attached = attach(&vhd);
    let volume = vhd.disk().unwrap().format("NTFS").unwrap().volume_path;
    std::fs::write(volume.join("file.txt"), "x").unwrap();
    let file = std::fs::File::open(volume.join("file.txt")).unwrap();
    let device = Volume::open(&volume).unwrap();
    for handle in [device.as_handle(), file.as_handle()] {
        let dependencies = storage_dependencies(handle, DependencyQuery::HOST_VOLUMES);
        println!("dependencies: {dependencies:?}");
    }
    let device = PathBuf::from(volume.to_str().unwrap().trim_end_matches('\\'));
    for path in [volume, device] {
        let backing = backing_virtual_disk(&path).unwrap().unwrap();
        println!("the file behind {}: {}", path.display(), backing.display());
        assert!(backing.exists());
        assert!(same_file(&backing, &share));
    }
}

/// The files of an ISO image are on a volume of their own.
#[test]
fn finds_the_volume_of_an_iso_image() {
    if !is_admin() {
        return;
    }
    let scratch = Scratch::new("iso-volume");
    let path = scratch.path("disc.iso");
    std::fs::write(&path, common::iso_image("FILE.TXT", b"hello")).unwrap();
    let disc = VirtualDisk::open(&path).read_only(true).open().unwrap();
    let flags = AttachFlags::READ_ONLY | AttachFlags::NO_DRIVE_LETTER;
    disc.attach().flags(flags).attach().unwrap();
    let _attached = Attached(&disc);
    println!("to write: {:?}", disc.disk());
    let disk = Disk::open_read_only(disc.physical_path().unwrap()).unwrap();
    // It isn't a hard disk, and has the number of a CD drive.
    assert_eq!(disk.number().unwrap_err().code(), codes::E_INVALIDARG);
    println!("attributes: {:?}", disk.attributes());
    println!("length: {:?}", disk.length());
    let volume = disk.wait_for_volume(MINUTE).unwrap();
    println!("volume: {}", volume.display());
    assert_eq!(disk.volumes().unwrap(), std::slice::from_ref(&volume));
    println!("online: {:?}", disk.bring_volume_online(MINUTE));
    assert_eq!(file_system(&volume), ("CDFS".into(), "TEST".into()));
    let file = volume.join("FILE.TXT");
    assert_eq!(std::fs::read(&file).unwrap(), b"hello");
    let backing = backing_virtual_disk(&file);
    println!("backing file: {backing:?}");
    println!("format: {:?}", disk.format("NTFS"));
}
