// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! `DeviceIoControl` and `CreateFileW` helpers shared by the disk and volume
//! types.

use core::ffi::c_void;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use winerror_rs::{Error, HResult, Result, codes};
use winutils_rs::sync::Event;
use winutils_rs::wide;

use crate::sys::wide_device;

/// Read and write access, the default for disks and volumes.
pub(crate) const READ_WRITE: u32 = GENERIC_READ | GENERIC_WRITE;
/// Only read access.
pub(crate) const READ: u32 = GENERIC_READ;

/// Opens a device such as `\\?\Volume{..}` or `\\.\PhysicalDrive1`, with or
/// without a trailing backslash.
pub(crate) fn open_device(
    path: &Path,
    access: u32,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> Result<OwnedHandle> {
    open(&wide_device(path)?, access, flags)
        .map_err(|error| error.context(format_args!("opening {}", path.display())))
}

/// Opens an existing file, folder or device at a NUL-terminated path.
fn open(wide: &[u16], access: u32, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<OwnedHandle> {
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
        return Err(Error::from_last_error());
    }
    // SAFETY: CreateFileW returned a new handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Opens an existing file or folder to ask Windows about it.
pub(crate) fn open_file(path: &Path) -> Result<OwnedHandle> {
    // Folders need the flag, and it doesn't change anything for files.
    open(&wide::argument(path)?, 0, FILE_FLAG_BACKUP_SEMANTICS)
        .map_err(|error| error.context(format_args!("opening {}", path.display())))
}

/// What a call in the background needs: it sets `event` once it's done.
///
/// The event's lowest bit keeps the call out of the completion port that the
/// handle may belong to. Whoever lent us the handle wouldn't know this call.
pub(crate) fn overlapped(event: &Event) -> OVERLAPPED {
    let event = event.as_handle().as_raw_handle();
    OVERLAPPED {
        hEvent: event.map_addr(|handle| handle | 1),
        ..Default::default()
    }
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
    let length = |bytes: usize| {
        u32::try_from(bytes)
            .map_err(|_| Error::with_detail(codes::E_INVALIDARG, "the buffer is too long"))
    };
    let (input_length, output_length) = (length(input.1)?, length(output.1)?);
    // The handle may have been opened for overlapped I/O, and then the call
    // can return before the device is done with the buffers.
    let event = Event::new(true, false)?;
    let mut overlapped = overlapped(&event);
    let overlapped = &raw mut overlapped;
    let mut returned = 0u32;
    // SAFETY: the caller promised the buffers are valid and match the IOCTL.
    // They and the OVERLAPPED live until the wait below is over.
    unsafe {
        let ok = DeviceIoControl(
            handle,
            code,
            input.0,
            input_length,
            output.0,
            output_length,
            core::ptr::null_mut(),
            overlapped,
        );
        if ok == 0 {
            let error = Error::from_last_error();
            if error.code() != HResult::from_win32(ERROR_IO_PENDING) {
                return Err(error);
            }
        }
        if GetOverlappedResult(handle, overlapped, &mut returned, 1) == 0 {
            return Err(Error::from_last_error());
        }
    }
    Ok(returned)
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
