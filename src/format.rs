// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Formatting volumes with `FormatEx2` from fmifs.dll.

use core::ffi::c_void;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_GEN_FAILURE;
use winerror_rs::{Error, Result, codes};
use winutils_rs::library::Library;

use crate::sys::{wide_device, wide_str};

// The fmifs.dll values this module uses.
const FM_MEDIA_FIXED: u32 = 12;
const FMIFS_FINISHED: u32 = 11;
const FMIFS_FORMAT_QUICK: u32 = 0x0000_0001;
const FMIFS_FORMAT_FORCE: u32 = 0x0000_0004;
const FMIFS_FORMAT_SHORT_NAMES_DISABLE: u32 = 0x0000_0040;
const FMIFS_FORMAT_TXF_DISABLE: u32 = 0x0000_2000;

#[repr(C)]
struct FormatEx2Param {
    major: u8,
    minor: u8,
    flags: u32,
    label: *const u16,
    cluster_size: u32,
    // Version 2.0 fields.
    udf_version: u16,
    context: usize,
    passes: u32,
    // Version 2.1 fields.
    log_file_size: u32,
}

impl FormatEx2Param {
    const fn empty() -> Self {
        Self {
            major: 0,
            minor: 0,
            flags: 0,
            label: core::ptr::null(),
            cluster_size: 0,
            udf_version: 0,
            context: 0,
            passes: 0,
            log_file_size: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FinishedInformation {
    success: u8,
    final_result: u32,
}

type Callback = unsafe extern "system" fn(packet: u32, length: u32, data: *mut c_void) -> u8;
type FormatEx2 = unsafe extern "system" fn(
    drive: *const u16,
    media: u32,
    file_system: *const u16,
    param: *mut FormatEx2Param,
    callback: Callback,
);

/// How to format a volume. The defaults are a quick format with no label,
/// without short names or transactional NTFS, even if the volume is in use.
#[derive(Clone, Debug)]
pub struct FormatOptions {
    /// The file system: `"NTFS"`, `"ReFS"`, `"FAT32"` or `"exFAT"`.
    pub file_system: String,
    /// The volume label.
    pub label: String,
    /// The cluster size in bytes, or 0 for the file system's default.
    pub cluster_size: u32,
    /// A quick format, which doesn't scan for bad sectors.
    pub quick: bool,
    /// Disable 8.3 short names.
    pub disable_short_names: bool,
    /// Disable transactional NTFS.
    pub disable_transactions: bool,
    /// Format a volume that is in use too: its open handles stop working.
    pub force: bool,
    /// How many times to try when the format fails, for example because
    /// another process is looking at the new volume.
    pub attempts: u32,
}

impl FormatOptions {
    /// Options for `file_system`, with the defaults for the rest.
    pub fn new(file_system: &str) -> Self {
        Self {
            file_system: file_system.to_owned(),
            label: String::new(),
            cluster_size: 0,
            quick: true,
            disable_short_names: true,
            disable_transactions: true,
            force: true,
            attempts: 3,
        }
    }
}

// FormatEx2's callback has no context pointer, so the result reaches the
// caller through this channel. `SERIAL` keeps formats in the process to one
// at a time, so each result reaches the right caller.
static FORMAT: Mutex<Option<Sender<Result<()>>>> = Mutex::new(None);
static SERIAL: Mutex<()> = Mutex::new(());

unsafe extern "system" fn callback(packet: u32, length: u32, data: *mut c_void) -> u8 {
    let has_result = length as usize >= size_of::<FinishedInformation>() && !data.is_null();
    if packet == FMIFS_FINISHED && has_result {
        // SAFETY: a Finished packet carries a FinishedInformation, which was
        // checked to be there.
        let info = unsafe { data.cast::<FinishedInformation>().read_unaligned() };
        let result = match (info.success != 0, info.final_result) {
            (true, _) => Ok(()),
            // Format can fail without a reason.
            (false, 0) => Err(Error::from_win32(ERROR_GEN_FAILURE)),
            (false, code) => Err(Error::from_win32(code)),
        };
        if let Some(sender) = FORMAT.lock().ok().as_deref().and_then(Option::as_ref) {
            let _ = sender.send(result);
        }
    }
    1
}

/// Formats the volume at `volume_path`, such as `\\?\Volume{..}`.
///
/// Needs administrator rights. Formats in the process run one at a time.
pub fn format_volume(volume_path: impl AsRef<Path>, options: &FormatOptions) -> Result<()> {
    format(volume_path.as_ref(), options)
}

fn format(volume_path: &Path, options: &FormatOptions) -> Result<()> {
    let fmifs = Library::load_system("fmifs.dll")?;
    // SAFETY: FormatEx2 has this signature.
    let format_ex2: FormatEx2 = unsafe { fmifs.symbol("FormatEx2")? };
    let volume = wide_device(volume_path)?;
    let file_system = wide_str(&options.file_system)?;
    let label = wide_str(&options.label)?;
    let flags = [
        (options.quick, FMIFS_FORMAT_QUICK),
        (options.force, FMIFS_FORMAT_FORCE),
        (
            options.disable_short_names,
            FMIFS_FORMAT_SHORT_NAMES_DISABLE,
        ),
        (options.disable_transactions, FMIFS_FORMAT_TXF_DISABLE),
    ];
    let flags = flags
        .iter()
        .filter(|(set, _)| *set)
        .fold(0, |flags, (_, flag)| flags | flag);

    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let (sender, receiver) = mpsc::channel();
    *FORMAT.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(sender);
    let mut result = Err(Error::new(codes::E_UNEXPECTED));
    for attempt in 0..options.attempts.max(1) {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut param = FormatEx2Param {
            major: 2,
            flags,
            label: label.as_ptr(),
            cluster_size: options.cluster_size,
            ..FormatEx2Param::empty()
        };
        // SAFETY: the strings are NUL-terminated and, with the parameters,
        // live across the call, which reports through the callback before it
        // returns.
        unsafe {
            format_ex2(
                volume.as_ptr(),
                FM_MEDIA_FIXED,
                file_system.as_ptr(),
                &mut param,
                callback,
            )
        };
        // FormatEx2 reports before it returns; the timeout only guards
        // against a missing report.
        result = receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| {
                Err(Error::with_detail(
                    codes::E_UNEXPECTED,
                    "FormatEx2 returned without a result",
                ))
            });
        if result.is_ok() {
            break;
        }
    }
    *FORMAT.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
    result.map_err(|error| {
        error.set_detail(format!(
            "formatting {} as {}",
            volume_path.display(),
            options.file_system
        ))
    })
}
