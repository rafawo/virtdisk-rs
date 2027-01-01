// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Notifications when device interfaces, such as volumes, arrive or leave.

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_MapCrToWin32Err, CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
    CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
    CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CM_Unregister_Notification,
    CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::Win32::Foundation::{ERROR_GEN_FAILURE, ERROR_SUCCESS};
use windows_sys::Win32::System::Ioctl::{GUID_DEVINTERFACE_DISK, GUID_DEVINTERFACE_VOLUME};
use winerror_rs::{Error, Result};
use winutils_rs::guid::Guid;
use winutils_rs::wide;

use crate::sys::{from_guid, guid};

/// The device interface class of volumes (`GUID_DEVINTERFACE_VOLUME`).
pub const VOLUME_INTERFACE: Guid = from_guid(GUID_DEVINTERFACE_VOLUME);

/// The device interface class of disks (`GUID_DEVINTERFACE_DISK`).
pub const DISK_INTERFACE: Guid = from_guid(GUID_DEVINTERFACE_DISK);

/// A device interface that arrived or left.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DeviceInterfaceEvent {
    /// `true` when the interface arrived, `false` when it left.
    pub arrived: bool,
    /// The interface class, such as [`VOLUME_INTERFACE`].
    pub class: Guid,
    /// The interface's path, which can be opened with `CreateFile`.
    pub symbolic_link: String,
}

type Callback = dyn Fn(DeviceInterfaceEvent) + Send + Sync;

/// A registration for device interface notifications (`CM_Register_Notification`),
/// removed on drop.
///
/// The callback runs on a system thread pool thread, where a panic in it is
/// caught and has no effect. Dropping the registration waits for running
/// callbacks to return, so don't drop it from inside its own callback.
///
/// ```no_run
/// # fn main() -> virtdisk_rs::Result<()> {
/// use std::sync::mpsc;
/// use virtdisk_rs::notify::{DeviceNotification, VOLUME_INTERFACE};
///
/// let (sender, arrivals) = mpsc::channel();
/// let _registration = DeviceNotification::device_interfaces(VOLUME_INTERFACE, move |event| {
///     if event.arrived {
///         let _ = sender.send(event.symbolic_link);
///     }
/// })?;
/// // Attach a virtual disk here, then:
/// println!("new volume: {:?}", arrivals.recv());
/// # Ok(())
/// # }
/// ```
#[must_use = "dropping the registration removes it"]
pub struct DeviceNotification {
    handle: HCMNOTIFICATION,
    /// From `Box::into_raw`, and freed on drop. Boxed twice, because the
    /// context that Windows passes to the callback is a thin pointer.
    callback: *mut Box<Callback>,
}

impl core::fmt::Debug for DeviceNotification {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceNotification")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

// SAFETY: the registration handle may be unregistered from any thread, and
// the callback is Send + Sync.
unsafe impl Send for DeviceNotification {}
// SAFETY: `&DeviceNotification` allows nothing.
unsafe impl Sync for DeviceNotification {}

impl DeviceNotification {
    /// Calls `callback` whenever an interface of `class` arrives or leaves.
    pub fn device_interfaces(
        class: Guid,
        callback: impl Fn(DeviceInterfaceEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let callback: Box<Callback> = Box::new(callback);
        let callback = Box::into_raw(Box::new(callback));
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            ..Default::default()
        };
        filter.u.DeviceInterface.ClassGuid = guid(class);
        let mut handle: HCMNOTIFICATION = core::ptr::null_mut();
        // SAFETY: the filter is valid for the call; the context points to the
        // box, which lives until the registration is removed in drop.
        let result = unsafe {
            CM_Register_Notification(&filter, callback.cast(), Some(trampoline), &mut handle)
        };
        if result != CR_SUCCESS {
            // SAFETY: the box is from `Box::into_raw`, and nothing was
            // registered that uses it.
            drop(unsafe { Box::from_raw(callback) });
            // SAFETY: a plain conversion.
            let code = unsafe { CM_MapCrToWin32Err(result, ERROR_GEN_FAILURE) };
            return Err(Error::from_win32(code).context(format_args!(
                "registering for device notifications (CONFIGRET {result})"
            )));
        }
        Ok(Self { handle, callback })
    }
}

impl Drop for DeviceNotification {
    fn drop(&mut self) {
        // SAFETY: the handle came from CM_Register_Notification, and the box
        // from `Box::into_raw`. Unregistering waits for running callbacks, so
        // nothing uses the box after it.
        unsafe {
            CM_Unregister_Notification(self.handle);
            drop(Box::from_raw(self.callback));
        }
    }
}

unsafe extern "system" fn trampoline(
    _notification: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    let arrived = match action {
        CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => true,
        CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => false,
        _ => return ERROR_SUCCESS,
    };
    // SAFETY: the context is the `Box<Callback>` the registration owns, and
    // for interface actions the data holds a class and a NUL-terminated link.
    let (callback, event) = unsafe {
        let callback = &*context.cast::<Box<Callback>>();
        // The link goes on behind the structure, so there can't be a reference
        // to it.
        let interface = &raw const (*data).u.DeviceInterface;
        let event = DeviceInterfaceEvent {
            arrived,
            class: from_guid((*interface).ClassGuid),
            symbolic_link: wide::from_wide_ptr_lossy((&raw const (*interface).SymbolicLink).cast()),
        };
        (callback, event)
    };
    // A panic must not unwind into the system thread.
    let _ = catch_unwind(AssertUnwindSafe(|| callback(event)));
    ERROR_SUCCESS
}
