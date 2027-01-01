// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Conversions shared by the Windows modules.

use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, WIN32_ERROR};
use windows_sys::Win32::Storage::Vhd as sys;
use windows_sys::core::GUID;
use winerror_rs::{Error, Result};
use winutils_rs::guid::Guid;
use winutils_rs::wide;

use crate::types::{DiskFormat, StorageType};

/// Turns a `WIN32_ERROR` return into a `Result`.
pub(crate) fn check(code: WIN32_ERROR) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::from_win32(code))
    }
}

/// Whether a return says that a buffer was too small. The documentation only
/// has `ERROR_INSUFFICIENT_BUFFER`.
pub(crate) fn too_small(code: WIN32_ERROR) -> bool {
    matches!(code, ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA)
}

/// Encodes the path of a file for a `PCWSTR` argument, as an absolute one: a
/// virtual disk remembers the path of its parent, and a background operation can
/// use its path when the program has another current folder.
pub(crate) fn wide_path(path: &Path) -> Result<Vec<u16>> {
    let absolute = std::path::absolute(path)
        .map_err(|error| Error::from(error).context(format_args!("the path {path:?}")))?;
    wide::argument(absolute)
}

/// Encodes the path of a volume or another device. A trailing backslash is
/// dropped, since with it the path names the root folder instead of the
/// device.
pub(crate) fn wide_device(path: &Path) -> Result<Vec<u16>> {
    let mut wide = wide::argument(path)?;
    if wide.ends_with(&[u16::from(b'\\'), 0]) {
        wide.remove(wide.len() - 2);
    }
    Ok(wide)
}

/// A pointer for an optional `PCWSTR` argument.
pub(crate) fn opt_ptr(text: &Option<Vec<u16>>) -> *const u16 {
    text.as_ref()
        .map_or(core::ptr::null(), |text| text.as_ptr())
}

pub(crate) const fn guid(guid: Guid) -> GUID {
    GUID {
        data1: guid.data1,
        data2: guid.data2,
        data3: guid.data3,
        data4: guid.data4,
    }
}

pub(crate) const fn from_guid(guid: GUID) -> Guid {
    Guid::from_fields(guid.data1, guid.data2, guid.data3, guid.data4)
}

pub(crate) const fn storage_type(storage: StorageType) -> sys::VIRTUAL_STORAGE_TYPE {
    sys::VIRTUAL_STORAGE_TYPE {
        DeviceId: storage.format.device_id(),
        VendorId: guid(storage.vendor),
    }
}

pub(crate) const fn from_storage_type(storage: sys::VIRTUAL_STORAGE_TYPE) -> StorageType {
    StorageType {
        format: DiskFormat::from_device_id(storage.DeviceId),
        vendor: from_guid(storage.VendorId),
    }
}

/// A zeroed buffer of at least `bytes` bytes, 8-byte aligned for the
/// variable-sized structures the API fills.
pub(crate) fn aligned_buffer(bytes: usize) -> Vec<u64> {
    vec![0u64; bytes.div_ceil(8).max(1)]
}

/// The strings of a list where each ends with a NUL, up to the empty string
/// that ends the list.
pub(crate) fn split_wide(units: &[u16]) -> impl Iterator<Item = &[u16]> {
    units
        .split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
}
