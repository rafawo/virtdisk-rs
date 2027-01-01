// Copyright (c) 2019-2026 Rafael Alcaraz Mercado. All rights reserved.
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your option.
// All files in the project carrying such notice may not be copied, modified, or distributed
// except according to those terms.
// THE SOURCE CODE IS AVAILABLE UNDER THE ABOVE CHOSEN LICENSE "AS IS", WITH NO WARRANTIES.

//! Handle ownership: raw handle conversions and borrowed views.

use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ops::Deref;
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle, RawHandle,
};

use crate::device::{Disk, Volume};
use crate::disk::VirtualDisk;

/// A view of a handle the caller doesn't own, as a [`VirtualDisk`],
/// [`Disk`] or [`Volume`]. It has every method of `T` through `Deref`, and
/// never closes the handle.
///
/// Make one with `T::borrow`, for example for a handle another library
/// opened and will close:
///
/// ```no_run
/// # fn main() -> virtdisk_rs::Result<()> {
/// use std::os::windows::io::AsHandle;
/// use virtdisk_rs::VirtualDisk;
///
/// let owner = VirtualDisk::open("disk.vhdx").open()?;
/// {
///     let view = VirtualDisk::borrow(owner.as_handle());
///     println!("{:?}", view.size()?);
/// } // The view is gone; the handle stays open.
/// println!("{:?}", owner.size()?);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Borrowed<'a, T> {
    inner: ManuallyDrop<T>,
    _handle: PhantomData<BorrowedHandle<'a>>,
}

impl<T> Deref for Borrowed<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> AsHandle for Borrowed<'_, T>
where
    T: AsHandle,
{
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.inner.as_handle()
    }
}

/// A borrowed [`VirtualDisk`].
pub type BorrowedVirtualDisk<'a> = Borrowed<'a, VirtualDisk>;
/// A borrowed [`Disk`].
pub type BorrowedDisk<'a> = Borrowed<'a, Disk>;
/// A borrowed [`Volume`].
pub type BorrowedVolume<'a> = Borrowed<'a, Volume>;

macro_rules! ownership {
    ($type:ident, $what:literal) => {
        impl AsHandle for $type {
            fn as_handle(&self) -> BorrowedHandle<'_> {
                self.handle.as_handle()
            }
        }

        impl AsRawHandle for $type {
            fn as_raw_handle(&self) -> RawHandle {
                self.handle.as_raw_handle()
            }
        }

        impl IntoRawHandle for $type {
            /// Gives up ownership: nothing closes the handle, and the
            /// caller must close it with `CloseHandle`.
            fn into_raw_handle(self) -> RawHandle {
                self.handle.into_raw_handle()
            }
        }

        impl FromRawHandle for $type {
            #[doc = concat!("Takes ownership of ", $what, " handle.")]
            ///
            /// # Safety
            ///
            #[doc = concat!("`handle` must be ", $what, " handle that is open and owned by nobody")]
            /// else; it is closed on drop.
            unsafe fn from_raw_handle(handle: RawHandle) -> Self {
                // SAFETY: the caller promised the handle is open and unowned.
                Self { handle: unsafe { OwnedHandle::from_raw_handle(handle) } }
            }
        }

        impl From<OwnedHandle> for $type {
            fn from(handle: OwnedHandle) -> Self {
                Self { handle }
            }
        }

        impl From<$type> for OwnedHandle {
            fn from(value: $type) -> Self {
                value.handle
            }
        }

        impl $type {
            #[doc = concat!("Wraps ", $what, " handle the caller owns. The same as `From<OwnedHandle>`.")]
            pub fn from_handle(handle: OwnedHandle) -> Self {
                Self { handle }
            }

            #[doc = concat!("A view of ", $what, " handle the caller doesn't own. Dropping the")]
            /// view leaves the handle open.
            pub fn borrow(handle: BorrowedHandle<'_>) -> Borrowed<'_, Self> {
                // SAFETY: the handle is open for the borrow's lifetime, and
                // ManuallyDrop never closes it.
                let handle = unsafe { OwnedHandle::from_raw_handle(handle.as_raw_handle()) };
                Borrowed {
                    inner: ManuallyDrop::new(Self { handle }),
                    _handle: PhantomData,
                }
            }
        }
    };
}

ownership!(
    VirtualDisk,
    "a virtual disk (from `OpenVirtualDisk` or `CreateVirtualDisk`)"
);
ownership!(Disk, "a disk device");
ownership!(Volume, "a volume");
