// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! `DeviceIoControl` and `CreateFileW` helpers shared by the disk and volume
//! types.

use std::os::windows::io::{FromRawHandle, OwnedHandle};

use core::ffi::c_void;

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use winerror_rs::{Error, Result};

use crate::sys::wide_str;

/// Read and write access, the default for disks and volumes.
pub(crate) const READ_WRITE: u32 = GENERIC_READ | GENERIC_WRITE;

/// Opens a device such as `\\?\Volume{..}` or `\\.\PhysicalDrive1`. A trailing
/// backslash is dropped, since with it the path names the root directory
/// instead of the device.
pub(crate) fn open_device(
    path: &str,
    access: u32,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<OwnedHandle> {
    let device = path.strip_suffix('\\').unwrap_or(path);
    let wide = wide_str(device)?;
    // SAFETY: the path is NUL-terminated and lives across the call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            OPEN_EXISTING,
            flags,
            core::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::from_last_error().set_detail(format!("opening {device}")));
    }
    // SAFETY: CreateFileW returned a new handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Sends `code` with raw input and output buffers and returns the bytes
/// written to the output.
///
/// # Safety
///
/// The pointers must be null with a length of 0, or valid for their lengths
/// (the output writable), and match what the IOCTL `code` expects.
pub(crate) unsafe fn raw(
    handle: HANDLE,
    code: u32,
    input: (*const c_void, usize),
    output: (*mut c_void, usize),
) -> Result<u32> {
    let mut returned = 0u32;
    // SAFETY: the caller promised the buffers are valid and match the IOCTL.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            input.0,
            input.1 as u32,
            output.0,
            output.1 as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(Error::from_last_error())
    } else {
        Ok(returned)
    }
}

/// No buffer.
pub(crate) const NONE_IN: (*const c_void, usize) = (core::ptr::null(), 0);
/// No buffer.
pub(crate) const NONE_OUT: (*mut c_void, usize) = (core::ptr::null_mut(), 0);

/// A structure as an IOCTL input buffer.
pub(crate) fn input<T>(value: &T) -> (*const c_void, usize) {
    ((value as *const T).cast(), size_of::<T>())
}

/// A structure as an IOCTL output buffer.
pub(crate) fn output<T>(value: &mut T) -> (*mut c_void, usize) {
    ((value as *mut T).cast(), size_of::<T>())
}

/// Sends an IOCTL that takes `value` and returns nothing.
///
/// # Safety
///
/// `I` must be the structure `code` takes.
pub(crate) unsafe fn send<I>(handle: HANDLE, code: u32, value: &I) -> Result<()> {
    // SAFETY: the caller promised `I` matches the IOCTL.
    unsafe { raw(handle, code, input(value), NONE_OUT) }.map(drop)
}

/// Sends an IOCTL that takes no input and fills an `O`.
///
/// # Safety
///
/// `O` must be the fixed-size structure `code` returns, valid when zeroed.
pub(crate) unsafe fn query<O>(handle: HANDLE, code: u32) -> Result<O> {
    // SAFETY: the caller promised `O` is valid when zeroed.
    let mut value: O = unsafe { core::mem::zeroed() };
    // SAFETY: the caller promised `O` matches the IOCTL.
    unsafe { raw(handle, code, NONE_IN, output(&mut value)) }?;
    Ok(value)
}
