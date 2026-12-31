# Changelog

All notable changes to this crate are documented here. The crate follows
[Semantic Versioning](https://semver.org/). The README carries the same entries.

## 3.0.0 - Unreleased

A rewrite on [windows-sys](https://crates.io/crates/windows-sys) 0.101 with owned handles, builders and typed flags. Breaking: see [Migrating from 2.0](README.md#migrating-from-20).

- Removed `build.rs` and the hardcoded Windows SDK version: `virtdisk.dll` ships with Windows and windows-sys links it without an SDK.
- `VirtualDisk` owns its handle (`std::os::windows::io::OwnedHandle`) and closes it on drop.
- Builders replace the versioned parameter structs: `VirtualDisk::open(path)`, `VirtualDisk::create(path)` and `disk.attach()` pick the parameter version from the options set.
- Flags are `bitflags` types: `AccessMask`, `OpenFlags`, `CreateFlags`, `AttachFlags`, `CompactFlags`, `MirrorFlags`, `ResizeFlags`, `DependencyFlags`, `DependencyQuery`.
- Each piece of `GetVirtualDiskInformation` has its own typed getter (`size`, `identifier`, `parent_location`, `provider_subtype`, `change_tracking` and so on), and each `SetVirtualDiskInformation` version its own setter.
- Long operations have `*_async` variants that return an `Operation`, with `progress`, `wait`, `wait_timeout` and `cancel`; dropping an unfinished one cancels it. `mirror` and `fork` always return one, and `CreateOptions::create_async` creates a disk that way.
- `change_tracking` has the whole ID that `query_changes` takes, as a `String` (2.0 cut it to 8 characters); `query_changes` returns every changed range as `Range<u64>`; `raw_scsi` takes slices; VHD set snapshots have `take_snapshot`, `delete_snapshot`, `apply_snapshot`, `set_snapshot_path`, `remove_snapshot_entry` and `set_default_snapshot_path`.
- `attached_virtual_disks` and `storage_dependencies` are free functions returning owned values.
- Disk and volume utilities, rewritten from the old `vhdutilities` and `diskutilities` modules: `Disk` (size, number, online, volumes, reading and writing a GPT layout, partition and format, expand volume), `Volume` (size, extents, NTFS details, extend, remount), `format_volume`, `backing_virtual_disk`, `attach_with_cache_mode` and `set_cache_mode`. They work with the right volume on disks that have several.
- `VirtualDisk`, `Disk` and `Volume` implement `AsRawHandle`, `IntoRawHandle`, `FromRawHandle` and `From<OwnedHandle>`, so a handle can be given up or taken over. `T::borrow` wraps a handle the caller doesn't own as a `Borrowed<T>`, which has every method of `T` and never closes it. Dropping a `VirtualDisk` attached without `PERMANENT_LIFETIME` detaches it, as before; the docs now say so.
- `notify::DeviceNotification` reports device interface arrivals and removals to a Rust closure. It and the format helper move here from winutils-rs, which no longer has them.
- `Volume::ntfs_info` reads `FSCTL_GET_NTFS_VOLUME_DATA` instead of parsing `fsutil` output, which changed format and broke volume expansion. `Disk::wait_for_volume` waits the full timeout, which the old loop did not.
- Every error is a `winerror_rs::Error`. GUIDs are `winutils_rs::guid::Guid`, re-exported as `virtdisk_rs::Guid`.
- Edition 2024, MSRV 1.85, licensed MIT OR Apache-2.0. The crate builds on every target; the flag and data types are portable.

## 2.0.0 - Jul 31, 2019

- Updated the hardcoded Windows 10 SDK version to 10.0.18362.0.

## 1.5.0 - Jan 4, 2019

- First stable version, with VHD and disk utilities for setting up container storage. Hardcoded to Windows 10 SDK 10.0.17763.0.

## 0.1.0 to 1.4.0 - Dec 19, 2018 to Jan 3, 2019

- Early versions, all yanked.
