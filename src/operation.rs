// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Asynchronous VirtDisk operations.

use std::any::Any;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Storage::Vhd as sys;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use winerror_rs::{Error, Result};
use winutils_rs::sync::{Event, Wait};

use crate::disk::VirtualDisk;
use crate::types::Progress;

/// A VirtDisk operation running in the background, such as a merge or a
/// mirror. Returned by the `*_async` methods of [`VirtualDisk`].
///
/// It borrows the disk, so the disk stays open while the operation runs.
/// Dropping an operation that hasn't finished cancels it and waits for the
/// cancellation, so the operation never outlives the memory it uses.
#[must_use = "dropping an operation cancels it"]
pub struct Operation<'a> {
    disk: &'a VirtualDisk,
    // Boxed so its address stays fixed while the operation runs, wherever
    // `Operation` moves.
    overlapped: Box<OVERLAPPED>,
    event: Event,
    // The parameters (and any strings they point to) the operation reads,
    // kept until it finishes.
    _parameters: Box<dyn Any>,
    finished: bool,
}

impl core::fmt::Debug for Operation<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Operation")
            .field("disk", self.disk)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<'a> Operation<'a> {
    /// Starts an operation: `start` gets the parameters, at their final
    /// address, and the `OVERLAPPED` to pass to the VirtDisk function, and
    /// returns its result. Both stay alive until the operation finishes.
    pub(crate) fn start<P: 'static>(
        disk: &'a VirtualDisk,
        parameters: P,
        start: impl FnOnce(&P, *const OVERLAPPED) -> u32,
    ) -> Result<Self> {
        let parameters = Box::new(parameters);
        let event = Event::new(true, false)?;
        let overlapped = Box::new(OVERLAPPED {
            hEvent: event.as_handle().as_raw_handle(),
            ..Default::default()
        });
        let result = start(&parameters, &*overlapped);
        let mut operation = Operation {
            disk,
            overlapped,
            event,
            _parameters: parameters,
            finished: false,
        };
        match result {
            0 => operation.finished = true,
            ERROR_IO_PENDING => {}
            code => {
                operation.finished = true;
                return Err(Error::from_win32(code));
            }
        }
        Ok(operation)
    }

    /// How far the operation is.
    pub fn progress(&self) -> Result<Progress> {
        let mut progress = sys::VIRTUAL_DISK_PROGRESS::default();
        // SAFETY: the disk handle is valid and the OVERLAPPED is the one the
        // operation was started with.
        crate::sys::check(unsafe {
            sys::GetVirtualDiskOperationProgress(self.disk.raw(), &*self.overlapped, &mut progress)
        })?;
        Ok(Progress {
            status: progress.OperationStatus,
            current: progress.CurrentValue,
            total: progress.CompletionValue,
        })
    }

    /// Whether the operation has finished, successfully or not.
    pub fn is_finished(&self) -> bool {
        self.finished || matches!(self.event.wait(Some(Duration::ZERO)), Ok(Wait::Signaled))
    }

    /// Waits for the operation to finish and returns its result.
    pub fn wait(mut self) -> Result<()> {
        self.finish(true).map(|_| ())
    }

    /// Waits up to `timeout` for the operation to finish. Returns `Ok(true)`
    /// once it has, `Ok(false)` if it is still running, or the operation's
    /// error.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<bool> {
        if self.finished {
            return Ok(true);
        }
        match self.event.wait(Some(timeout))? {
            Wait::TimedOut => Ok(false),
            Wait::Signaled => self.finish(true),
        }
    }

    /// Asks the operation to stop. It still has to finish: wait for it, or
    /// drop it, which waits.
    pub fn cancel(&self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        // SAFETY: the disk handle is valid and the OVERLAPPED is the
        // operation's.
        let ok = unsafe { CancelIoEx(self.disk.raw(), &*self.overlapped) };
        if ok == 0 {
            Err(Error::from_last_error())
        } else {
            Ok(())
        }
    }

    fn finish(&mut self, wait: bool) -> Result<bool> {
        if self.finished {
            return Ok(true);
        }
        let mut transferred = 0u32;
        // SAFETY: the disk handle is valid and the OVERLAPPED is the
        // operation's; with `wait` the call returns only once it is done.
        let ok = unsafe {
            GetOverlappedResult(
                self.disk.raw(),
                &*self.overlapped,
                &mut transferred,
                wait.into(),
            )
        };
        self.finished = true;
        if ok == 0 {
            Err(Error::from_last_error())
        } else {
            Ok(true)
        }
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.cancel();
            // Wait for the cancellation, so the OVERLAPPED and the event are
            // not freed while the operation still uses them.
            let _ = self.finish(true);
        }
    }
}
