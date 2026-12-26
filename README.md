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
| `VirtualDisk::open`, `OpenOptions` | Open read-write, read-only, info-only, a VHD set snapshot, or with the older access-mask parameters |
| `VirtualDisk::create`, `CreateOptions` | Create a dynamic, fixed or differencing disk, or a copy of another disk |
| `disk.attach()`, `AttachOptions` | Attach to the host, optionally only a byte range |
| `compact`, `merge`, `expand`, `resize` | Change the disk, with `*_async` variants returning an `Operation` |
| `mirror`, `break_mirror`, `fork`, `complete_fork` | Copy a disk while it is in use |
| `size`, `identifier`, `parent_location`, `change_tracking`, ... | Typed getters for each kind of disk information, and matching setters |
| `metadata_items`, `metadata`, `set_metadata`, `delete_metadata` | VHDX metadata items |
| `query_changes` | Ranges changed since a resilient change tracking ID |
| `take_snapshot`, `apply_snapshot`, `delete_snapshot`, ... | VHD set snapshots |
| `raw_scsi` | Send a SCSI command to the disk |
| `attached_physical_paths`, `storage_dependencies` | Host-wide queries |

## Design

- The public API takes and returns Rust types: paths, `Guid`, `Range<u64>`, slices, enums and `bitflags`. windows-sys is an internal detail, and CI checks that none of its types appear in the documentation.
- The versioned parameter structs of the C API are gone. Builders set the options, and the crate picks the parameter version they need.
- An `Operation` borrows its disk and owns the `OVERLAPPED` and event the operation uses. Dropping it before it finishes cancels the operation and waits, so nothing outlives the memory the system writes to.
- Every error is a [`winerror_rs::Error`](https://docs.rs/winerror-rs), which carries the Win32 code as an `HRESULT` and its system message. The VHD specific codes, such as `ERROR_VHD_INVALID_FILE_SIZE`, are in `winerror_rs::codes`.
- The crate builds on every target, so code using it can be checked anywhere. The flag and data types are portable; everything that calls VirtDisk is Windows only.

## Migrating from 2.0

| 2.0 | 3.0 |
| --- | --- |
| `virtdisk::VirtualDisk::open(storage_type, path, access, flags, Some(&params))` | `VirtualDisk::open(path).flags(..).read_only(..).open()`, or `.access(..).rw_depth(..)` for the older parameters |
| `VirtualDisk::create(storage_type, path, access, sd, flags, 0, &params, None)` | `VirtualDisk::create(path).size(..).block_size(..).parent(..).source(..).flags(..).create()` |
| `attach(sd, flags, 0, &params, None)` | `attach().flags(..).security_descriptor(..).restricted_range(..).attach()` |
| `detach(flags, 0)` | `detach()` |
| `get_physical_path() -> String` | `physical_path() -> PathBuf` |
| `get_all_attached_physical_paths()` | `attached_physical_paths()` |
| `get_information(version)` and `GetVirtualDiskInfoWrapper` | `size()`, `identifier()`, `parent_location()`, `provider_subtype()`, `change_tracking()` and the other getters |
| `set_information(&info)` | `set_parent_path`, `set_identifier`, `set_change_tracking` and the other setters |
| `get_storage_dependency_information(flags, version)` | `storage_dependencies(handle, DependencyQuery)` |
| `enumerate_metadata`, `get_metadata` | `metadata_items`, `metadata` |
| `compact`, `merge`, `expand`, `resize` with an `Option<&Overlapped>` | The same names, synchronous, plus `*_async` returning an `Operation` |
| `get_operation_progress(&overlapped)` | `Operation::progress` |
| `mirror(flags, &params, &overlapped)`, `fork(..)` | `mirror(path, MirrorFlags) -> Operation`, `fork(path, existing_file) -> Operation` |
| `query_changes(id, offset, length, flags, &mut ranges)` | `query_changes(id, range) -> Vec<Range<u64>>` |
| `take_snapshot_vhdset`, `delete_snapshot_vhdset`, `apply_snapshot_vhdset`, `modify_vhdset` | `take_snapshot`, `delete_snapshot`, `apply_snapshot`, `set_snapshot_path`, `remove_snapshot_entry`, `set_default_snapshot_path` |
| `raw_scsi_virtual_disk(&params, flags)` | `raw_scsi(cdb, ScsiData, sense, srb_flags, rsvd_handle)` |
| `u32` flags built from `*::Flag` enums | `bitflags` types such as `OpenFlags::NO_PARENTS` |
| `WinResult<T>`, `WinResultCode` | `winerror_rs::Result<T>`, `winerror_rs::Error` |
| `virtdiskdefs` structs | Gone |

## Development

```text
git clone https://github.com/rafawo/virtdisk-rs.git
cd virtdisk-rs
cargo test
```

On Windows the tests create real disk files in the temporary folder. The attach tests need an elevated prompt and skip themselves otherwise.

## Changelog

The same entries are in [CHANGELOG.md](CHANGELOG.md).

### 3.0.0 - Unreleased

A rewrite on [windows-sys](https://crates.io/crates/windows-sys) 0.101 with owned handles, builders and typed flags. Breaking: see [Migrating from 2.0](#migrating-from-20).

- Removed `build.rs` and the hardcoded Windows SDK version: `virtdisk.dll` ships with Windows and windows-sys links it without an SDK.
- `VirtualDisk` owns its handle (`std::os::windows::io::OwnedHandle`) and closes it on drop.
- Builders replace the versioned parameter structs: `VirtualDisk::open(path)`, `VirtualDisk::create(path)` and `disk.attach()` pick the parameter version from the options set.
- Flags are `bitflags` types: `AccessMask`, `OpenFlags`, `CreateFlags`, `AttachFlags`, `CompactFlags`, `MirrorFlags`, `ResizeFlags`, `DependencyFlags`, `DependencyQuery`.
- Each piece of `GetVirtualDiskInformation` has its own typed getter (`size`, `identifier`, `parent_location`, `provider_subtype`, `change_tracking` and so on), and each `SetVirtualDiskInformation` version its own setter.
- Long operations have `*_async` variants that return an `Operation`, with `progress`, `wait`, `wait_timeout` and `cancel`; dropping an unfinished one cancels it. `mirror` and `fork` always return one.
- `query_changes` returns every changed range as `Range<u64>`; `raw_scsi` takes slices; VHD set snapshots have `take_snapshot`, `delete_snapshot`, `apply_snapshot`, `set_snapshot_path`, `remove_snapshot_entry` and `set_default_snapshot_path`.
- `attached_physical_paths` and `storage_dependencies` are free functions returning owned values.
- Every error is a `winerror_rs::Error`. GUIDs are `winutils_rs::guid::Guid`, re-exported as `virtdisk_rs::Guid`.
- Edition 2024, MSRV 1.85, licensed MIT OR Apache-2.0. The crate builds on every target; the flag and data types are portable.

### 2.0.0 - Jul 31, 2019

- Updated the hardcoded Windows 10 SDK version to 10.0.18362.0.

### 1.5.0 - Jan 4, 2019

- First stable version, with VHD and disk utilities for setting up container storage. Hardcoded to Windows 10 SDK 10.0.17763.0.

### 0.1.0 to 1.4.0 - Dec 19, 2018 to Jan 3, 2019

- Early versions, all yanked.

## Minimum supported Rust version

1.85.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
