// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Operations that run in the background.

use std::any::Any;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::ptr::NonNull;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    DuplicateHandle, ERROR_IO_PENDING, ERROR_SUCCESS, HANDLE, WIN32_ERROR,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::Storage::Vhd as sys;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use winerror_rs::{Error, Result, codes};
use winutils_rs::sync::{Event, Wait};

use crate::disk::VirtualDisk;
use crate::ioctl::overlapped;
use crate::sys::check;
use crate::types::Progress;

/// A VirtDisk operation that runs in the background, such as a merge, a mirror
/// or the creation of a disk.
///
/// `T` is what [`wait`](Self::wait) returns: nothing for the `*_async` methods
/// of [`VirtualDisk`], and the new disk for
/// [`CreateOptions::create_async`](crate::CreateOptions::create_async).
///
/// Dropping an operation that hasn't finished cancels it and waits for the
/// cancellation, so that it never outlives the memory it uses. Windows also
/// cancels an operation once the thread that started it ends. The operation
/// itself can move to other threads, and be stored anywhere.
///
/// An operation has a handle of its own to the disk, so the disk stays open, and
/// attached, until the operation is gone as well as the [`VirtualDisk`].
#[must_use = "dropping an operation cancels it"]
pub struct Operation<T = ()> {
    // Dropped before the handle, which it uses.
    pending: Pending,
    disk: OwnedHandle,
    /// Makes what `wait` returns of the handle to the disk.
    output: fn(OwnedHandle) -> T,
}

impl<T> core::fmt::Debug for Operation<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Operation")
            .field("finished", &self.is_finished())
            .finish_non_exhaustive()
    }
}

impl Operation {
    /// Starts an operation on `disk`. `start` gets the handle, the parameters
    /// and the `OVERLAPPED` for the VirtDisk function, which all stay as they
    /// are until the operation has finished, and returns the function's result.
    pub(crate) fn start<P: 'static>(
        disk: &VirtualDisk,
        parameters: P,
        start: impl FnOnce(HANDLE, &P, *mut OVERLAPPED) -> WIN32_ERROR,
    ) -> Result<Self> {
        let disk = disk.handle.try_clone()?;
        let pending = Pending::start(parameters, |parameters, overlapped| {
            let disk = disk.as_raw_handle();
            (disk, start(disk, parameters, overlapped))
        })?;
        Ok(Self {
            pending,
            disk,
            output: drop,
        })
    }
}

impl Operation<VirtualDisk> {
    /// Starts to create a disk. `start` is as in [`Operation::start`], and also
    /// gets where `CreateVirtualDisk` puts the new disk's handle.
    pub(crate) fn create<P: 'static>(
        parameters: P,
        start: impl FnOnce(&P, *mut OVERLAPPED, &mut HANDLE) -> WIN32_ERROR,
    ) -> Result<Self> {
        let mut handle: HANDLE = core::ptr::null_mut();
        let pending = Pending::start(parameters, |parameters, overlapped| {
            let result = start(parameters, overlapped, &mut handle);
            (handle, result)
        })?;
        Ok(Self {
            pending,
            // SAFETY: the function succeeded, so the handle is a new one that
            // nothing else owns.
            disk: unsafe { OwnedHandle::from_raw_handle(handle) },
            output: |handle| VirtualDisk { handle },
        })
    }
}

impl<T> Operation<T> {
    /// How far the operation is.
    pub fn progress(&self) -> Result<Progress> {
        self.pending.progress()
    }

    /// Whether the operation has finished, successfully or not.
    pub fn is_finished(&self) -> bool {
        self.pending.is_finished()
    }

    /// Waits for the operation to finish and returns its result.
    ///
    /// A [mirror](VirtualDisk::mirror) or a [fork](VirtualDisk::fork) only
    /// finishes when it's told to: waiting for one before that never returns.
    pub fn wait(mut self) -> Result<T> {
        self.pending.finish()?;
        Ok((self.output)(self.disk))
    }

    /// Waits up to `timeout` for the operation to finish. Returns `Ok(true)`
    /// once it has, `Ok(false)` if it is still running, or the operation's
    /// error.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<bool> {
        self.pending.wait_timeout(timeout)
    }

    /// Asks the operation to stop. It still has to finish: wait for it, or
    /// drop it, which waits. An operation that was cancelled in time ends with
    /// `ERROR_OPERATION_ABORTED`.
    pub fn cancel(&self) -> Result<()> {
        self.pending.cancel()
    }

    /// An event that is set once the operation has finished, for functions that
    /// wait for several things at once, such as `WaitForMultipleObjects`. This
    /// handle can only be waited for.
    pub fn event(&self) -> BorrowedHandle<'_> {
        self.pending.waitable.as_handle()
    }
}

/// An operation the system works on, and the memory that it uses.
struct Pending {
    /// The disk the operation works on, which the [`Operation`] keeps open.
    disk: HANDLE,
    /// Until the operation has finished, the system can write to it at any
    /// time: only use raw pointers.
    memory: NonNull<Memory<dyn Any>>,
    event: Event,
    /// The same event, for the caller. If anyone else could set it, the memory
    /// would be freed while the system still uses it.
    waitable: OwnedHandle,
    /// How the operation ended, once that is known.
    result: Option<Result<()>>,
}

/// Another handle to `event`, which can only be waited for.
fn waitable(event: &Event) -> Result<OwnedHandle> {
    let mut handle: HANDLE = core::ptr::null_mut();
    // SAFETY: the event is open, and a handle of this process.
    let ok = unsafe {
        let process = GetCurrentProcess();
        let event = event.as_handle().as_raw_handle();
        DuplicateHandle(process, event, process, &mut handle, SYNCHRONIZE, 0, 0)
    };
    if ok == 0 {
        return Err(Error::from_last_error());
    }
    // SAFETY: DuplicateHandle made a new handle, which nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// What the system uses while an operation runs. It is on the heap, so that it
/// stays where it is.
struct Memory<P: ?Sized> {
    overlapped: OVERLAPPED,
    /// The parameters, with the texts they point to.
    parameters: P,
}

// SAFETY: every call that `&Pending` and `&mut Pending` make may come from any
// thread, and only the system uses the memory while the operation runs. Once it
// has finished, all that is left to do is free it.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    /// `start` gets the parameters and the `OVERLAPPED`, and returns the disk
    /// and the result of the VirtDisk function.
    fn start<P: 'static>(
        parameters: P,
        start: impl FnOnce(&P, *mut OVERLAPPED) -> (HANDLE, WIN32_ERROR),
    ) -> Result<Self> {
        let event = Event::new(true, false)?;
        let waitable = waitable(&event)?;
        let memory = NonNull::from(Box::leak(Box::new(Memory {
            overlapped: overlapped(&event),
            parameters,
        })));
        // SAFETY: the memory is valid until `Pending` frees it. The system only
        // reads the parameters, so they can be shared with it.
        let (disk, code) = unsafe {
            let memory = memory.as_ptr();
            start(&(*memory).parameters, &raw mut (*memory).overlapped)
        };
        let result = match code {
            ERROR_IO_PENDING => None,
            // Windows may not have set the event then.
            ERROR_SUCCESS => Some(event.set()),
            code => Some(Err(Error::from_win32(code))),
        };
        let pending = Self {
            disk,
            memory,
            event,
            waitable,
            result,
        };
        match &pending.result {
            Some(Err(error)) => Err(error.clone()),
            _ => Ok(pending),
        }
    }

    fn overlapped(&self) -> *mut OVERLAPPED {
        // SAFETY: the memory is valid until `self` is dropped, and this only
        // computes an address.
        unsafe { &raw mut (*self.memory.as_ptr()).overlapped }
    }

    fn progress(&self) -> Result<Progress> {
        let mut progress = sys::VIRTUAL_DISK_PROGRESS::default();
        // SAFETY: the disk is open and the operation was started with this
        // OVERLAPPED.
        check(unsafe {
            sys::GetVirtualDiskOperationProgress(self.disk, self.overlapped(), &mut progress)
        })?;
        Ok(Progress {
            status: progress.OperationStatus,
            current: progress.CurrentValue,
            total: progress.CompletionValue,
        })
    }

    fn is_finished(&self) -> bool {
        self.result.is_some() || matches!(self.event.wait(Some(Duration::ZERO)), Ok(Wait::Signaled))
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Result<bool> {
        if self.result.is_none() && self.event.wait(Some(timeout))? == Wait::TimedOut {
            return Ok(false);
        }
        self.finish().map(|()| true)
    }

    fn cancel(&self) -> Result<()> {
        if self.result.is_some() {
            return Ok(());
        }
        // SAFETY: the disk is open and the OVERLAPPED is the operation's.
        if unsafe { CancelIoEx(self.disk, self.overlapped()) } != 0 {
            return Ok(());
        }
        let error = Error::from_last_error();
        if error.code() == codes::ERROR_NOT_FOUND {
            // It has just finished.
            return Ok(());
        }
        Err(error)
    }

    /// Waits for the operation to finish, and keeps its result for the next
    /// time.
    fn finish(&mut self) -> Result<()> {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let mut transferred = 0u32;
        // SAFETY: the disk is open and the OVERLAPPED is the operation's. The
        // call returns once the operation has finished.
        let ok = unsafe { GetOverlappedResult(self.disk, self.overlapped(), &mut transferred, 1) };
        let result = if ok == 0 {
            Err(Error::from_last_error())
        } else {
            Ok(())
        };
        self.result = Some(result.clone());
        result
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.result.is_none() {
            let _ = self.cancel();
            // The system uses the memory until the operation has finished.
            let _ = self.finish();
        }
        // SAFETY: the memory came from `Box::leak`, and nothing uses it any
        // more.
        drop(unsafe { Box::from_raw(self.memory.as_ptr()) });
    }
}
