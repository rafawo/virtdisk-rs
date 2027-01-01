// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! What the tests on Windows share.

// Each of the test programs uses a part of this.
#![allow(dead_code)]

use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::Duration;

use virtdisk_rs::{AttachFlags, VirtualDisk, attached_virtual_disks};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
use winutils_rs::security::Token;

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;
/// How long volumes get to show up.
pub const MINUTE: Duration = Duration::from_secs(60);

/// A temporary folder, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        Self::in_folder(&std::env::temp_dir(), name)
    }

    pub fn in_folder(folder: &Path, name: &str) -> Self {
        let name = format!("virtdisk-rs-{name}-{}", std::process::id());
        let folder = folder.join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Scratch(folder)
    }

    pub fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether this process has the administrator rights that attaching a disk
/// needs. A test that gets `false` has nothing to do, which isn't allowed on CI.
pub fn is_admin() -> bool {
    let is_admin = Token::current_process().unwrap().is_elevated().unwrap();
    if !is_admin {
        let on_ci = std::env::var_os("CI").is_some();
        assert!(!on_ci, "CI has to run the tests as an administrator");
        println!("skipped: this needs administrator rights");
    }
    is_admin
}

/// An attached disk. It's detached on drop, so that a failed assertion doesn't
/// leave it attached.
pub struct Attached<'a>(pub &'a VirtualDisk);

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let _ = self.0.detach();
    }
}

pub fn attach(disk: &VirtualDisk) -> Attached<'_> {
    let options = disk.attach().flags(AttachFlags::NO_DRIVE_LETTER);
    options.attach().expect("attach the disk");
    Attached(disk)
}

/// A completion port, as a program can have one for its own calls with a handle.
pub struct CompletionPort(OwnedHandle);

impl CompletionPort {
    pub fn new(handle: BorrowedHandle<'_>) -> Self {
        // SAFETY: the handle is open, and null asks for a new port.
        let port =
            unsafe { CreateIoCompletionPort(handle.as_raw_handle(), core::ptr::null_mut(), 0, 1) };
        assert!(!port.is_null(), "{}", std::io::Error::last_os_error());
        // SAFETY: the port is new, and nothing else owns it.
        Self(unsafe { OwnedHandle::from_raw_handle(port) })
    }

    /// Whether the port has got a call, and takes it out.
    pub fn got_one(&self) -> bool {
        let (mut bytes, mut key, mut call) = (0, 0, core::ptr::null_mut());
        let port = self.0.as_raw_handle();
        // SAFETY: the port is open, and the results are writable.
        unsafe { GetQueuedCompletionStatus(port, &mut bytes, &mut key, &mut call, 100) };
        !call.is_null()
    }
}

/// Whether both paths end in the same file of the same folder. The path of the
/// temporary folder can be written in several ways.
pub fn same_file(a: &Path, b: &Path) -> bool {
    let end = |path: &Path| {
        let mut names = path.iter().rev().map(|name| name.to_ascii_lowercase());
        (names.next(), names.next())
    };
    end(a) == end(b)
}

/// Whether the disk in `file` is attached.
pub fn is_attached(file: &Path) -> bool {
    let attached = attached_virtual_disks().unwrap();
    attached.iter().any(|path| same_file(path, file))
}

/// An ISO 9660 image, called `TEST`, with one file.
pub fn iso_image(name: &str, data: &[u8]) -> Vec<u8> {
    const SECTOR: usize = 2048;
    const SECTORS: u32 = 64;
    const LITTLE_PATHS: u32 = 18;
    const BIG_PATHS: u32 = 19;
    const ROOT: u32 = 20;
    const FILE: u32 = 21;

    // Most numbers are there in both byte orders.
    let both32 = |n: u32| [n.to_le_bytes(), n.to_be_bytes()].concat();
    let both16 = |n: u16| [n.to_le_bytes(), n.to_be_bytes()].concat();
    let record = |id: &[u8], sector: u32, length: usize, is_folder: bool| {
        let mut record = vec![0u8; 33];
        record[2..10].copy_from_slice(&both32(sector));
        record[10..18].copy_from_slice(&both32(length as u32));
        // 2020-01-01.
        record[18..21].copy_from_slice(&[120, 1, 1]);
        record[25] = if is_folder { 2 } else { 0 };
        record[28..32].copy_from_slice(&both16(1));
        record[32] = id.len() as u8;
        record.extend(id);
        if record.len() % 2 == 1 {
            record.push(0);
        }
        record[0] = record.len() as u8;
        record
    };

    let mut image = vec![0u8; SECTORS as usize * SECTOR];
    let mut put = |sector: u32, offset: usize, data: &[u8]| {
        let at = sector as usize * SECTOR + offset;
        image[at..at + data.len()].copy_from_slice(data);
    };
    put(16, 0, b"\x01CD001\x01");
    // Texts are filled up with spaces.
    put(16, 8, &[b' '; 64]);
    put(16, 40, b"TEST");
    put(16, 80, &both32(SECTORS));
    put(16, 120, &both16(1));
    put(16, 124, &both16(1));
    put(16, 128, &both16(SECTOR as u16));
    // The length of the path table, which has only the root folder.
    put(16, 132, &both32(10));
    put(16, 140, &LITTLE_PATHS.to_le_bytes());
    put(16, 148, &BIG_PATHS.to_be_bytes());
    put(16, 156, &record(&[0], ROOT, SECTOR, true));
    put(16, 190, &[b' '; 623]);
    for date in 0..4 {
        put(16, 813 + date * 17, b"0000000000000000");
    }
    put(16, 881, &[1]);
    put(17, 0, b"\xffCD001\x01");
    put(LITTLE_PATHS, 0, &[1, 0, ROOT as u8, 0, 0, 0, 1, 0, 0, 0]);
    put(BIG_PATHS, 0, &[1, 0, 0, 0, 0, ROOT as u8, 0, 1, 0, 0]);
    let file = format!("{name};1");
    let folder = [
        record(&[0], ROOT, SECTOR, true),
        record(&[1], ROOT, SECTOR, true),
        record(file.as_bytes(), FILE, data.len(), false),
    ];
    put(ROOT, 0, &folder.concat());
    put(FILE, 0, data);
    image
}
