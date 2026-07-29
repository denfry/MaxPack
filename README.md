# MaxPack

[![CI](https://github.com/denfry/MaxPack/actions/workflows/ci.yml/badge.svg)](https://github.com/denfry/MaxPack/actions/workflows/ci.yml)
[![Rust 1.93+](https://img.shields.io/badge/Rust-1.93%2B-orange.svg)](https://www.rust-lang.org/)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

MaxPack is a lossless archive format with a native desktop GUI and CLI that
dispatches different kinds of data to reversible storage pipelines. The
current codebase implements phase 1: a safe streaming baseline on which global
deduplication and stronger codecs can be added.

> [!IMPORTANT]
> MaxPack is experimental. The MXP format is versioned, but compatibility is not
> guaranteed until the first stable release. Keep an independent copy of
> important data.

The complete design and phase gates are in
[ARCHITECTURE.md](ARCHITECTURE.md). The original Russian requirements are
preserved in [docs/SPECIFICATION.ru.md](docs/SPECIFICATION.ru.md).

## Phase-1 capabilities

- `pack`, `unpack`, `list`, and `test` commands
- native desktop GUI with file pickers, drag-and-drop, progress, and cancellation
- streaming zstd compression with automatic `store` fallback when zstd expands
  a file
- BLAKE3 and SHA-256 for every file and the committed archive
- separately compressed manifest and block directory
- fixed commit footer and no-clobber transactional output
- `--verify` decode-to-hash-sink before the archive becomes visible
- UTF-8 names, empty files/directories, basic permissions, mtime, attributes,
  and non-following symlink capture
- traversal, absolute-path, Windows device-name, symlink-parent, duplicate-path,
  integer-overflow, allocation, and decompression-size checks
- bounded streaming buffers; file size is not bounded by available RAM
- Ctrl+C cancellation that never commits the temporary archive

Phase 1 writes one independent block per file. CDC deduplication, solid grouping,
LZMA2 dispatch, container recompression, encryption, recovery records, and
extreme mode intentionally belong to later approved phases.

## Build and use

Rust 1.93 or newer is required.

```powershell
cargo build --release

# Desktop interface (Windows)
target\release\maxpack-gui.exe

# Command-line interface
target\release\maxpack.exe pack <input...> -o archive.mxp --max --verify
target\release\maxpack.exe unpack archive.mxp -d restored
target\release\maxpack.exe list archive.mxp
target\release\maxpack.exe test archive.mxp
```

In the GUI, use **Pack** to add files or folders and choose the output `.mxp`
file. Use **Unpack** to select an archive and destination. **Inspect** lists
archive contents and runs a full integrity test. Files can be dropped directly
onto the relevant tab.

`--fast` uses zstd level 19. The phase-1 `--max` profile uses zstd level 22;
phase 3 will replace the latter with the architecture's LZMA2 dispatcher.
`--memory` lowers the effective zstd level at conservative thresholds rather
than silently ignoring a small budget. Block-level use of `--threads` begins in
phase 3; phase 1 reports that it uses one streaming worker.

## Roadmap

- [x] Safe streaming MXP format, zstd/store, integrity and transactional writes
- [x] Native GUI, CLI, property tests, parser mutation tests and Silesia baseline
- [ ] Global Gear CDC and cross-file BLAKE3 deduplication
- [ ] Codec dispatcher, solid grouping, BCJ/delta filters and LZMA2 max mode
- [ ] Exact reversible recompression for supported containers
- [ ] Extreme context-mixing mode, encryption and recovery records

## Tests

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The suite includes binary-format unit tests, unsafe-path regressions,
corruption/no-clobber/cancellation integration tests, Unicode and empty-entry
round trips, and 32 generated arbitrary-byte round trips per run. The fuzz
targets under `fuzz/` parse arbitrary superblocks, footers, manifests, block
directories, and archive paths without filesystem write access.

## Silesia phase-1 baseline

Corpus source:
[Sebastian Deorowicz, Silesia compression corpus](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia).
The official page reports 12 files totalling 211,938,580 bytes. The benchmark
download used here is:

```text
URL:    https://sun.aei.polsl.pl/~sdeor/corpus/silesia.zip
Bytes:  68,182,744
SHA256: 0626e25f45c0ffb5dc801f13b7c82a3b75743ba07e3a71835a41e3d9f63c77af
```

Measured on 2026-07-29 with Rust 1.93.1, Windows 10.0.19045, AMD64 Family 25
Model 80, 12 logical processors:

| Profile | Input bytes | Archive bytes | Stored/input | Pack + verify | Peak working set |
|---|---:|---:|---:|---:|---:|
| phase-1 `--fast` (zstd 19) | 211,938,580 | 52,913,850 | 24.967% | 95.642 s | 98,467,840 B |
| phase-1 `--max` (zstd 22) | 211,938,580 | 52,380,867 | 24.715% | 143.262 s | 795,398,144 B |

The result stores each of the 12 corpus files as an independent frame, so it is
not a solid-compression claim. Independent `test` passes took 0.585 s (`fast`)
and 0.565 s (`max`); both decoded and verified all 211,938,580 logical bytes.

Run [scripts/benchmark-silesia.ps1](scripts/benchmark-silesia.ps1) to download,
hash-check, extract, build, pack, verify, test, and unpack the corpus into a
fresh timestamped directory.

## Contributing and security

Bug reports and focused pull requests are welcome. Read
[CONTRIBUTING.md](CONTRIBUTING.md) before changing the format or extraction
policy. Please report parser, path traversal, resource-exhaustion, and integrity
issues privately as described in [SECURITY.md](SECURITY.md).

MaxPack is available under your choice of the
[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) license.
