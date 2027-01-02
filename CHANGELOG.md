# Changelog

All notable changes to this crate are documented here. The crate follows
[Semantic Versioning](https://semver.org/). The README carries the same entries.

## 3.0.0 - Unreleased

A rewrite on [windows-sys](https://crates.io/crates/windows-sys) 0.101 with owned handles, builders and typed flags. Breaking: see [Migrating from 2.0](README.md#migrating-from-20).

- Removed `build.rs` and the hardcoded Windows SDK version: `virtdisk.dll` ships with Windows and windows-sys links it without an SDK.
- `VirtualDisk` owns its handle (`std::os::windows::io::OwnedHandle`) and closes it on drop.
- Builders replace the versioned parameter structs: `VirtualDisk::open(path)`, `VirtualDisk::create(path)` and `disk.attach()` pick the parameter version from the options set.
- Flags are `bitflags` types, one for each function that takes some, such as `OpenFlags`, `CreateFlags`, `AttachFlags` and `ForkFlags`.
- Each piece of `GetVirtualDiskInformation` has its own typed getter (`size`, `identifier`, `parent_location`, `provider_subtype`, `change_tracking` and so on), and each `SetVirtualDiskInformation` version its own setter. 2.0's `get_information` could write to memory that it had just freed, if the answer was long, such as the path of a parent.
- Long operations have `*_async` variants that return an `Operation`, with `progress`, `wait`, `wait_timeout`, `cancel` and `event`; dropping an unfinished one cancels it. It has its own handle to the disk, so it can be kept in a struct or sent to another thread. `mirror` and `fork` always return one, and `CreateOptions::create_async` creates a disk that way.
- `change_tracking` has the whole ID that `query_changes` takes, as a `String` (2.0 cut it to 8 characters); `query_changes` returns every changed range as `Range<u64>`; `raw_scsi` builds a command from slices; VHD set snapshots have `take_snapshot`, `delete_snapshot`, `apply_snapshot`, `set_snapshot_file`, `remove_snapshot_entry` and `set_default_snapshot_file`.
- `attached_virtual_disks` and `storage_dependencies` are free functions returning owned values.
- Disk and volume utilities, rewritten from the old `vhdutilities` and `diskutilities` modules: `Disk` (size, number, online and read-only, volumes, reading and writing a GPT layout, partition and format, grow a partition, expand a volume), `Volume` (size, extents, NTFS details, extend, online and offline), `format_volume`, `backing_virtual_disk`, `AttachOptions::cache_mode` and `set_cache_mode`. They work with the right volume on disks that have several, and on ISO images.
- Relative paths are made absolute before Windows gets them, except for `set_parent_locator` and the files of a VHD set, where Windows needs a path from the disk's folder. A path with a null character is an error instead of a shorter path.
- What Windows doesn't handle is avoided or an error: a new VHD set always gets a file for its data, an ISO file can't be the source of a new disk or be opened with `AccessMask::METAOPS`, a VHD set isn't opened with `IGNORE_RELATIVE_PARENT_LOCATOR`, and a command for a shared disk has at most 16 bytes.
- `expand_volume` works with sectors of 4096 bytes, and changes nothing if the volume doesn't have NTFS. An error of `format_volume` says why: the old one was always the same. A label that the file system can't have is an error too, where Windows formats the volume without one.
- Only the functions that say so bring a disk or volume online. The old `volume_path` always did it.
- The path of a volume ends with a backslash, and is a `PathBuf`: it's the volume's root folder, whose files can be listed. Without it, it was the volume's device.
- `VirtualDisk`, `Disk` and `Volume` implement `AsRawHandle`, `IntoRawHandle`, `FromRawHandle` and `From<OwnedHandle>`, so a handle can be given up or taken over. `T::borrow` wraps a handle the caller doesn't own as a `Borrowed<T>`, which has every method of `T` and never closes it. Dropping a `VirtualDisk` attached without `PERMANENT_LIFETIME` detaches it, as before; the docs now say so.
- `notify::DeviceNotification` reports device interface arrivals and removals to a Rust closure. It and the format helper move here from winutils-rs, which no longer has them.
- `Volume::ntfs_info` reads `FSCTL_GET_NTFS_VOLUME_DATA` instead of parsing `fsutil` output, which changed format and broke volume expansion. Waiting for a volume takes the full timeout, which the old loop did not. `bring_volume_online` also brings back the volumes that Windows Server 2022 can lose if several disks with the same ID come and go at the same time.
- Every error is a `winerror_rs::Error`. GUIDs are `winutils_rs::guid::Guid`, re-exported as `virtdisk_rs::Guid`.
- Edition 2024, MSRV 1.85, licensed MIT OR Apache-2.0. The crate builds on every target; the flag and data types are portable.

## 2.0.0 - Jul 31, 2019

- Updated the hardcoded Windows 10 SDK version to 10.0.18362.0.

## 1.5.0 - Jan 4, 2019

- First stable version, with VHD and disk utilities for setting up container storage. Hardcoded to Windows 10 SDK 10.0.17763.0.

## 0.1.0 to 1.4.0 - Dec 19, 2018 to Jan 3, 2019

- Early versions, all yanked.
