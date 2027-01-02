# virtdisk-rs

[![crates.io](https://img.shields.io/crates/v/virtdisk-rs.svg)](https://crates.io/crates/virtdisk-rs)
[![docs.rs](https://docs.rs/virtdisk-rs/badge.svg)](https://docs.rs/virtdisk-rs)
[![CI](https://github.com/rafawo/virtdisk-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/rafawo/virtdisk-rs/actions/workflows/ci.yml)

Safe, idiomatic Rust wrappers of the Windows [VirtDisk](https://learn.microsoft.com/windows/win32/api/virtdisk/) API: create, open, attach, merge, resize, compact, mirror and fork VHD, VHDX and VHD set files, track their changes with resilient change tracking, and read and write their metadata.

```rust
use virtdisk_rs::{AttachFlags, Merge, VirtualDisk};

// A 1 GiB dynamic base disk and a differencing disk on top of it.
VirtualDisk::create("base.vhdx").size(1 << 30).create()?;
let child = VirtualDisk::create("child.vhdx").parent("base.vhdx").create()?;

// Attach it without a drive letter (needs administrator rights).
child.attach().flags(AttachFlags::NO_DRIVE_LETTER).attach()?;
println!("attached as {}", child.physical_path()?.display());
child.detach()?;

// Merge the child into its parent in the background, watching progress.
let merge = child.merge_async(Merge::Range { source_depth: 1, target_depth: 2 })?;
println!("{:?}", merge.progress()?);
merge.wait()?;
```

## API

| Item | What it does |
| --- | --- |
| `VirtualDisk` | An open virtual disk, closed on drop |
| `VirtualDisk::open`, `OpenOptions` | Open read-write, read-only (ISO images too), info-only, a VHD set snapshot, or with the older access-mask parameters |
| `VirtualDisk::create`, `CreateOptions` | Create a dynamic, fixed or differencing disk, or a copy of another disk, whole or only what changed; `create_async` does it in the background |
| `disk.attach()`, `AttachOptions` | Attach to the host, optionally only a byte range or one partition, or with another write cache mode, which `set_cache_mode` changes later |
| `compact`, `merge`, `expand`, `resize` | Change the disk, with `*_async` variants |
| `Operation` | A change that runs in the background: its progress, waiting, cancelling, and the event for functions that wait for several things |
| `mirror`, `break_mirror`, `fork`, `complete_fork` | Copy a disk while it is in use |
| `size`, `identifier`, `parent_location`, `change_tracking`, ... | Typed getters for each kind of disk information, and matching setters |
| `metadata_items`, `metadata`, `set_metadata`, `delete_metadata` | VHDX metadata items |
| `query_changes` | Ranges changed since a resilient change tracking ID |
| `take_snapshot`, `apply_snapshot`, `delete_snapshot`, ... | VHD set snapshots |
| `raw_scsi`, `RawScsi` | Send a SCSI command to the disk |
| `attached_virtual_disks`, `storage_dependencies` | Host-wide queries |
| `disk.disk()`, `Disk` | The disk device of an attached virtual disk: size, number, online or read-only, volumes, GPT layout |
| `Disk::format`, `create_data_partition`, `format_volume` | Partition a disk as GPT and format its data volume |
| `Disk::initialize_gpt`, `set_partitions`, `volume_on` | The same step by step, for a layout of your own |
| `Disk::expand_volume`, `expand_volume_on`, `grow_partition`, `Volume` | Grow a partition and its NTFS file system after growing the disk; volume size, place on the disks, NTFS details, online and offline |
| `Disk::bring_volume_online`, `wait_for_volume`, `wait_for_volume_on`, `notify::DeviceNotification` | Get the volume of a disk that was just attached; device interface arrival and removal callbacks |
| `backing_virtual_disk` | The virtual disk file behind a volume or a file on it |
| `into_raw_handle`, `from_raw_handle`, `borrow`, `Borrowed` | Give up, take over or borrow the handle of a `VirtualDisk`, `Disk` or `Volume` |

## Design

- The public API takes and returns Rust types: paths, `Guid`, `Range<u64>`, slices, enums and `bitflags`. windows-sys is an internal detail, and CI checks that none of its types appear in the documentation.
- The versioned parameter structs of the C API are gone. Builders set the options, and the crate picks the parameter version they need.
- An `Operation` owns the `OVERLAPPED`, the event and the parameters that the system uses, and a handle to its disk, so it can be stored next to the disk or sent to another thread. Dropping it before it finishes cancels the operation and waits, so nothing outlives the memory the system writes to. Windows cancels an operation when the thread that started it ends, so start one on a thread that lives long enough.
- What the helpers choose, the caller can choose too: `Disk::format` makes the usual partitions and formats the last one, and `initialize_gpt`, `set_partitions`, `wait_for_volume_on`, `Volume::set_online` and `format_volume` are its steps.
- Reading and waiting change nothing. Windows leaves new disks or volumes offline if its settings say so (`san` in `diskpart`, `mountvol /N`), and only the functions that say so bring them online.
- Every error is a [`winerror_rs::Error`](https://docs.rs/winerror-rs), which carries the Win32 code as an `HRESULT` and its system message, and often what the crate was doing: `{error:#}` prints that too. The VHD specific codes, such as `ERROR_VHD_INVALID_FILE_SIZE`, are in `winerror_rs::codes`.
- Formatting goes through `FormatEx2` from fmifs.dll, whose callback has no context pointer. The result reaches the caller through a channel behind a static `Mutex`, and formats in one process run one at a time.
- Microsoft doesn't document `FormatEx2`, nor the two storage IOCTLs behind `AttachOptions::cache_mode` and `set_cache_mode`. Everything else uses documented APIs.
- The crate builds on every target, so code using it can be checked anywhere. The flag and data types are portable; everything that calls VirtDisk is Windows only.

## Migrating from 2.0

| 2.0 | 3.0 |
| --- | --- |
| `virtdisk::VirtualDisk::open(storage_type, path, access, flags, Some(&params))` | `VirtualDisk::open(path).flags(..).read_only(..).open()`, or `.access(..).rw_depth(..)` for the older parameters |
| `VirtualDisk::create(storage_type, path, access, sd, flags, 0, &params, None)` | `VirtualDisk::create(path).size(..).block_size(..).parent(..).source(..).flags(..).create()` |
| `attach(sd, flags, 0, &params, None)` | `attach().flags(..).security_descriptor(..).restricted_range(..).attach()` |
| `detach(flags, 0)` | `detach()` |
| `get_physical_path() -> String` | `physical_path() -> PathBuf` |
| `get_all_attached_physical_paths() -> Vec<String>` | `attached_virtual_disks() -> Vec<PathBuf>` |
| `get_information(version)` and `GetVirtualDiskInfoWrapper` | `size()`, `identifier()`, `parent_location()`, `provider_subtype()`, `change_tracking()` and the other getters |
| `set_information(&info)` | `set_parent_path`, `set_identifier`, `set_change_tracking` and the other setters |
| `get_storage_dependency_information(flags, version)` | `storage_dependencies(handle, DependencyQuery)` |
| `enumerate_metadata`, `get_metadata` | `metadata_items`, `metadata` |
| `compact`, `merge`, `expand`, `resize` with an `Option<&Overlapped>` | The same names, synchronous, plus `*_async` returning an `Operation` |
| `get_operation_progress(&overlapped)` | `Operation::progress` |
| `mirror(flags, &params, &overlapped)`, `fork(..)` | `mirror(path, MirrorFlags) -> Operation`, `fork(path, ForkFlags) -> Operation` |
| `query_changes(id, offset, length, flags, &mut ranges)` | `query_changes(id, range) -> Vec<Range<u64>>` |
| `take_snapshot_vhdset`, `delete_snapshot_vhdset`, `apply_snapshot_vhdset`, `modify_vhdset` | `take_snapshot`, `delete_snapshot`, `apply_snapshot`, `set_snapshot_file`, `remove_snapshot_entry`, `set_default_snapshot_file`. `apply_snapshot` takes the ID to keep the current data under, or `None` to drop it |
| `raw_scsi_virtual_disk(&params, flags)` | `raw_scsi(cdb).data_in(&mut buffer).sense(&mut sense).send()` |
| `u32` flags built from `*::Flag` enums | `bitflags` types such as `OpenFlags::NO_PARENTS` |
| `vhdutilities::create_vhd(path, gb, block_mb)` | `create(path).size(..).block_size(..).create()` |
| `open_vhd(path, read_only)` | `open(path).read_only(..).flags(PARENT_CACHED_IO \| IGNORE_RELATIVE_PARENT_LOCATOR).open()` |
| `create_diff_vhd(path, parent, block_mb)` | `create(path).parent(..).block_size(..).open_flags(CACHED_IO).create()`. A block size of 0 is now the default of the format, and was the parent's |
| `create_vhd_from_source(path, source, block_mb)` | `create(path).source(..).block_size(..).open_flags(CACHED_IO).create()` |
| `mount_vhd(disk, flags, cache_mode)`, `dismount_vhd` | `attach().flags(..).cache_mode(..).attach()`, and `disk()?.set_online()` if Windows may leave the disk offline; `detach()` |
| `mount_vhd_temporarily_for_setup` | The same with `NO_DRIVE_LETTER \| BYPASS_DEFAULT_ENCRYPTION_POLICY` and `CacheMode::DISABLE_FLUSHING` |
| `mount_vhd_permanently_for_use` | The same with `NO_DRIVE_LETTER \| PERMANENT_LIFETIME \| NO_SECURITY_DESCRIPTOR \| BYPASS_DEFAULT_ENCRYPTION_POLICY` and `CacheMode::CACHE_METADATA` |
| `create_base_vhd(path, gb, block_mb, fs)` | `create(path)`, attach it as `mount_vhd_temporarily_for_setup` did, then `disk()?.format(fs)` |
| `open_vhd_backed_disk`, `get_vhd_volume_path` | `disk()`, then `Disk::bring_volume_online(timeout)` |
| `get_vhd_from_filename` | `backing_virtual_disk`, which returns `Option<PathBuf>` |
| `set_vhd_caching_mode` | `set_cache_mode(CacheMode)` |
| `get_physical_vhd_size_in_kb` | `size()?.physical_size / 1024` |
| `expand_vhd(disk, size)` | `resize(size, ResizeFlags::empty())` when `size()?.virtual_size` is smaller |
| `merge_diff_vhd`, `wait_for_vhd_operation` | `merge_async(Merge::Range { source_depth: 1, target_depth: 2 })?.wait()` |
| `diskutilities::Disk::open(path, access, flags)` | `Disk::open(path)`, or `Disk::from_handle` |
| `wrap_handle`, `release_handle`, `get_handle` | `from_raw_handle` or `from_handle`, `into_raw_handle`, `as_raw_handle` or `as_handle` |
| `Disk::force_online`, `force_online_disk` | `Disk::set_online` |
| `Disk::volume_path`, `volume_path_disk` | `Disk::bring_volume_online(timeout)`, or `Disk::wait_for_volume` and `Disk::volumes`, which leave everything as it is. Their paths end with a backslash |
| `Disk::format(fs) -> PartitionInfo` | `Disk::format(fs) -> FormattedVolume`, with public fields |
| `force_online_volume` | `Volume::open(path)?.set_online()`, after `set_offline()` to do all that the old function did |
| `get_ntfsinfo`, which parsed `fsutil` output | `Volume::ntfs_info`, from `FSCTL_GET_NTFS_VOLUME_DATA` |
| `winutils_rs::diskformat` (`FormatEx2` bindings) | `format_volume(path, &FormatOptions)` |
| `winutils_rs::utilities::CmNotification` | `notify::DeviceNotification`, with a Rust closure |
| `WinResult<T>`, `WinResultCode` | `winerror_rs::Result<T>`, `winerror_rs::Error` |
| `virtdiskdefs` structs, `MountedVolume` | Gone |

## Development

```text
git clone https://github.com/rafawo/virtdisk-rs.git
cd virtdisk-rs
cargo test
```

On Windows the tests create real disk files in the temporary folder. The tests that attach, partition or format disks need an elevated prompt and skip themselves otherwise. CI runs all of them on Windows Server 2022 and 2025, and those of `tests/device.rs` once more with automount turned off.

The items whose documentation says "**Not tested**" have no test on Windows. For options whose effect doesn't show, such as `OpenFlags::CACHED_IO` and `MirrorFlags::ENABLE_SMB_COMPRESSION`, the tests only know that Windows takes them.

## Changelog

The same entries are in [CHANGELOG.md](CHANGELOG.md).

### 3.0.0 - Unreleased

A rewrite on [windows-sys](https://crates.io/crates/windows-sys) 0.101 with owned handles, builders and typed flags. Breaking: see [Migrating from 2.0](#migrating-from-20).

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

### 2.0.0 - Jul 31, 2019

- Updated the hardcoded Windows 10 SDK version to 10.0.18362.0.

### 1.5.0 - Jan 4, 2019

- First stable version, with VHD and disk utilities for setting up container storage. Hardcoded to Windows 10 SDK 10.0.17763.0.

### 0.1.0 to 1.4.0 - Dec 19, 2018 to Jan 3, 2019

- Early versions, all yanked.

## Minimum supported versions

Rust 1.85, and Windows 10 1809 or Windows Server 2019.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
