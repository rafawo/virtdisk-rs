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
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_IO_DEVICE;
use winerror_rs::{Error, HResult, Result, codes};
use winutils_rs::library::Library;
use winutils_rs::wide;

use crate::device::Volume;
use crate::sys::wide_device;

// The fmifs.dll values this module uses.
const FM_MEDIA_FIXED: u32 = 12;
const FMIFS_FORMAT_QUICK: u32 = 0x0000_0001;
const FMIFS_FORMAT_FORCE: u32 = 0x0000_0004;
const FMIFS_FORMAT_SHORT_NAMES_DISABLE: u32 = 0x0000_0040;
const FMIFS_FORMAT_TXF_DISABLE: u32 = 0x0000_2000;

// The packets that FormatEx2 sends to its callback.
const FMIFS_INCOMPATIBLE_FILE_SYSTEM: u32 = 3;
const FMIFS_ACCESS_DENIED: u32 = 6;
const FMIFS_MEDIA_WRITE_PROTECTED: u32 = 7;
const FMIFS_CANT_LOCK: u32 = 8;
const FMIFS_CANT_QUICK_FORMAT: u32 = 9;
const FMIFS_IO_ERROR: u32 = 10;
const FMIFS_FINISHED: u32 = 11;
const FMIFS_BAD_LABEL: u32 = 12;
const FMIFS_CLUSTER_SIZE_TOO_SMALL: u32 = 16;
const FMIFS_CLUSTER_SIZE_TOO_BIG: u32 = 17;
const FMIFS_VOLUME_TOO_SMALL: u32 = 18;
const FMIFS_VOLUME_TOO_BIG: u32 = 19;
const FMIFS_NO_MEDIA_IN_DEVICE: u32 = 20;
const FMIFS_CLUSTERS_COUNT_BEYOND_32_BITS: u32 = 21;
const FMIFS_DEVICE_OFFLINE: u32 = 24;
const FMIFS_FORMAT_HARDWARE_FAILURE: u32 = 31;
const FMIFS_CLUSTER_SIZE_ILLEGAL: u32 = 35;
const FMIFS_CLUSTER_SIZE_SECTOR_SIZE_MISMATCH: u32 = 36;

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

/// How to format a volume: by default quickly, with no label, and without the
/// short names and the transactions of NTFS.
#[derive(Clone, Debug)]
#[must_use = "nothing is formatted until this is given to a function that does"]
pub struct FormatOptions {
    file_system: String,
    label: String,
    cluster_size: u32,
    quick: bool,
    short_names: bool,
    transactions: bool,
    force: bool,
    attempts: u32,
}

impl FormatOptions {
    /// Formats a volume as `file_system`: `"NTFS"`, `"ReFS"`, `"FAT32"` or
    /// `"exFAT"`.
    pub fn new(file_system: &str) -> Self {
        Self {
            file_system: file_system.to_owned(),
            label: String::new(),
            cluster_size: 0,
            quick: true,
            short_names: false,
            transactions: false,
            force: false,
            attempts: 3,
        }
    }

    /// The volume label: up to 32 UTF-16 code units for NTFS and ReFS, and up to
    /// 11 for FAT32 and exFAT. Those two can't have any of
    /// `" * + , . / : ; < = > ? [ \ ] |` in it, and FAT32 takes only ASCII
    /// characters and makes letters upper case.
    ///
    /// A label that the file system can't have is an error, and then nothing is
    /// erased.
    pub fn label(mut self, label: &str) -> Self {
        self.label = label.to_owned();
        self
    }

    /// The cluster size in bytes; 0 picks the file system's default.
    pub fn cluster_size(mut self, bytes: u32) -> Self {
        self.cluster_size = bytes;
        self
    }

    /// A quick format, the default, doesn't read the whole volume to look for bad
    /// sectors. A virtual disk has none of its own, and Windows Server 2025 refuses
    /// to do it for NTFS on one, with `ERROR_INVALID_FUNCTION`.
    pub fn quick(mut self, quick: bool) -> Self {
        self.quick = quick;
        self
    }

    /// Give files short names (8.3) as well. Only for NTFS. The computer can have
    /// them turned off for all volumes (`fsutil 8dot3name`).
    pub fn short_names(mut self, short_names: bool) -> Self {
        self.short_names = short_names;
        self
    }

    /// Support transactions (TxF). Only for NTFS.
    pub fn transactions(mut self, transactions: bool) -> Self {
        self.transactions = transactions;
        self
    }

    /// Format a volume that is in use too. Its open handles stop working.
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// How many times to try, a second apart, if the format fails for a reason
    /// that can go away, such as another program that looks at a new volume. 3
    /// by default.
    pub fn attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    fn is(&self, file_system: &str) -> bool {
        self.file_system.eq_ignore_ascii_case(file_system)
    }

    /// Why the file system can't have the label, if so. Windows doesn't say it:
    /// it formats the volume without one, or with other characters.
    fn label_problem(&self) -> Option<&'static str> {
        let fat = self.is("FAT") || self.is("FAT32");
        let (longest, refused) = if fat || self.is("exFAT") {
            (11, "\"*+,./:;<=>?[\\]|")
        } else if self.is("NTFS") || self.is("ReFS") {
            (32, "")
        } else {
            return None;
        };
        if self.label.encode_utf16().count() > longest {
            Some("the label is too long for the file system")
        } else if self.label.contains(|c| c < ' ' || refused.contains(c)) {
            Some("the label has a character that the file system can't have in one")
        } else if fat && !self.label.is_ascii() {
            Some("the label has characters that aren't ASCII")
        } else {
            None
        }
    }

    fn flags(&self) -> u32 {
        let ntfs = self.is("NTFS");
        [
            (self.quick, FMIFS_FORMAT_QUICK),
            (self.force, FMIFS_FORMAT_FORCE),
            (ntfs && !self.short_names, FMIFS_FORMAT_SHORT_NAMES_DISABLE),
            (ntfs && !self.transactions, FMIFS_FORMAT_TXF_DISABLE),
        ]
        .iter()
        .filter(|(set, _)| *set)
        .fold(0, |flags, (_, flag)| flags | flag)
    }
}

/// What FormatEx2 says about a format.
enum Report {
    /// Something that can make it fail, as a packet of its own. The last packet
    /// then has no code.
    Problem(Problem),
    /// The last packet: success, or a Win32 code.
    Finished(core::result::Result<(), u32>),
}

/// Why a format fails.
struct Problem {
    code: HResult,
    text: &'static str,
    /// Whether another attempt can go better.
    passing: bool,
}

impl Problem {
    fn from_packet(packet: u32) -> Option<Self> {
        const ARGUMENT: HResult = codes::ERROR_INVALID_PARAMETER;
        let (code, text, passing) = match packet {
            FMIFS_INCOMPATIBLE_FILE_SYSTEM => {
                (ARGUMENT, "the volume can't have this file system", false)
            }
            FMIFS_ACCESS_DENIED => (codes::ERROR_ACCESS_DENIED, "access denied", true),
            FMIFS_MEDIA_WRITE_PROTECTED => (
                codes::ERROR_WRITE_PROTECT,
                "the volume is write-protected",
                false,
            ),
            FMIFS_CANT_LOCK => (
                codes::ERROR_SHARING_VIOLATION,
                "the volume is in use, and the format isn't forced",
                true,
            ),
            FMIFS_CANT_QUICK_FORMAT => (ARGUMENT, "the volume can't be formatted quickly", false),
            FMIFS_IO_ERROR | FMIFS_FORMAT_HARDWARE_FAILURE => (
                HResult::from_win32(ERROR_IO_DEVICE),
                "the disk failed",
                true,
            ),
            FMIFS_BAD_LABEL => (ARGUMENT, "the file system can't have this label", false),
            FMIFS_CLUSTER_SIZE_TOO_SMALL => (ARGUMENT, "the cluster size is too small", false),
            FMIFS_CLUSTER_SIZE_TOO_BIG => (ARGUMENT, "the cluster size is too big", false),
            FMIFS_CLUSTER_SIZE_ILLEGAL => (
                ARGUMENT,
                "the file system can't have this cluster size",
                false,
            ),
            FMIFS_CLUSTER_SIZE_SECTOR_SIZE_MISMATCH => (
                ARGUMENT,
                "the cluster size doesn't fit the sector size",
                false,
            ),
            FMIFS_CLUSTERS_COUNT_BEYOND_32_BITS => {
                (ARGUMENT, "the volume has too many clusters", false)
            }
            FMIFS_VOLUME_TOO_SMALL => (
                ARGUMENT,
                "the volume is too small for the file system",
                false,
            ),
            FMIFS_VOLUME_TOO_BIG => (ARGUMENT, "the volume is too big for the file system", false),
            FMIFS_NO_MEDIA_IN_DEVICE => (codes::ERROR_NOT_READY, "the drive is empty", true),
            FMIFS_DEVICE_OFFLINE => (codes::ERROR_NOT_READY, "the volume is offline", true),
            _ => return None,
        };
        Some(Self {
            code,
            text,
            passing,
        })
    }
}

// FormatEx2's callback has no context pointer, so its reports reach the caller
// through this channel. `SERIAL` keeps formats in the process to one at a time,
// so each report reaches the right caller.
static REPORTS: Mutex<Option<Sender<Report>>> = Mutex::new(None);
static SERIAL: Mutex<()> = Mutex::new(());

unsafe extern "system" fn callback(packet: u32, length: u32, data: *mut c_void) -> u8 {
    let has_result = length as usize >= size_of::<FinishedInformation>() && !data.is_null();
    let report = if packet == FMIFS_FINISHED && has_result {
        // SAFETY: this packet carries a FinishedInformation, which was checked
        // to be there.
        let info = unsafe { data.cast::<FinishedInformation>().read_unaligned() };
        Some(Report::Finished(match info.success {
            0 => Err(info.final_result),
            _ => Ok(()),
        }))
    } else {
        Problem::from_packet(packet).map(Report::Problem)
    };
    if let Some(report) = report {
        let reports = REPORTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = &*reports {
            let _ = sender.send(report);
        }
    }
    1
}

/// How a format ended: with the first problem that FormatEx2 reported, if it
/// failed.
fn ended(reports: &Receiver<Report>) -> core::result::Result<(), Problem> {
    let mut problem = None;
    // FormatEx2 reports before it returns; the timeout only guards against a
    // missing report.
    while let Ok(report) = reports.recv_timeout(Duration::from_secs(5)) {
        match report {
            Report::Problem(next) => problem = problem.or(Some(next)),
            Report::Finished(Ok(())) => return Ok(()),
            Report::Finished(Err(code)) => {
                return Err(problem.unwrap_or(Problem {
                    code: match code {
                        // It doesn't always say why.
                        0 => codes::ERROR_GEN_FAILURE,
                        code => HResult::from_win32(code),
                    },
                    text: "the format failed",
                    passing: true,
                }));
            }
        }
    }
    Err(problem.unwrap_or(Problem {
        code: codes::E_UNEXPECTED,
        text: "FormatEx2 returned without a result",
        passing: true,
    }))
}

/// Formats the volume at `volume_path`, such as `\\?\Volume{..}`, which brings it
/// online as well.
///
/// Needs administrator rights. Formats in the process run one at a time.
pub fn format_volume(volume_path: impl AsRef<Path>, options: &FormatOptions) -> Result<()> {
    let volume_path = volume_path.as_ref();
    format(volume_path, options).map_err(|error| {
        error.context(format_args!(
            "formatting {} as {}",
            volume_path.display(),
            options.file_system
        ))
    })
}

fn format(volume_path: &Path, options: &FormatOptions) -> Result<()> {
    if let Some(problem) = options.label_problem() {
        return Err(Error::with_detail(codes::ERROR_INVALID_PARAMETER, problem));
    }
    let fmifs = Library::load_system("fmifs.dll")?;
    // SAFETY: FormatEx2 has this signature.
    let format_ex2: FormatEx2 = unsafe { fmifs.symbol("FormatEx2")? };
    let volume = wide_device(volume_path)?;
    let file_system = wide::argument(&options.file_system)?;
    let label = wide::argument(&options.label)?;
    let mut param = FormatEx2Param {
        major: 2,
        flags: options.flags(),
        label: label.as_ptr(),
        cluster_size: options.cluster_size,
        ..FormatEx2Param::empty()
    };

    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let report_to = |sender| {
        *REPORTS.lock().unwrap_or_else(PoisonError::into_inner) = sender;
    };
    let mut attempt = 1;
    let result = loop {
        // With automount off, new volumes are offline, and can't be formatted.
        let online = Volume::open(volume_path).and_then(|volume| volume.set_online());
        let (sender, reports) = mpsc::channel();
        report_to(Some(sender));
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
        match (ended(&reports), online) {
            // Windows has them off by default, and FormatEx2 no known flag for them.
            (Ok(()), _) if options.short_names && options.is("NTFS") => {
                break Volume::open(volume_path).and_then(|volume| volume.turn_on_short_names());
            }
            (Ok(()), _) => break Ok(()),
            (Err(problem), _) if problem.passing && attempt < options.attempts => {
                attempt += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            // FormatEx2 has no reason for a volume that it can't open.
            (Err(problem), Err(error)) if problem.code == codes::ERROR_GEN_FAILURE => {
                break Err(error);
            }
            (Err(problem), _) => break Err(Error::with_detail(problem.code, problem.text)),
        }
    };
    report_to(None);
    result
}
