# MaxPack Architecture

Status: proposed
Format name: MXP
Initial format version: 1
Last updated: 2026-07-29

## 1. Goals and constraints

MaxPack is a lossless, cross-platform archiver that optimizes for compression
ratio. It analyzes each input and dispatches it to a suitable reversible
pipeline instead of applying one codec to every byte stream.

The design has five non-negotiable properties:

1. `unpack(pack(input))` reproduces file contents byte-for-byte.
2. Metadata that the target platform can represent is restored faithfully.
3. Untrusted archives cannot write outside the selected destination.
4. A 100 GB input can be packed with an 8 GB memory limit.
5. Unsupported or unproven transforms fail closed to ordinary compression or
   storage; they never approximate the source.

MaxPack does not promise meaningful compression for encrypted, random, or
already optimally compressed data. `analyze` reports that limitation directly.

## 2. Language and implementation strategy

The implementation will use stable Rust.

Rust is preferred over C++20 because the archive reader is an untrusted-input
parser and benefits materially from memory safety, checked integer arithmetic,
exhaustive enums, and explicit error propagation. Rust also has suitable
streaming libraries for the first three implementation phases:

- `clap`: CLI parsing
- `blake3` and `sha2`: content and archive integrity
- `zstd`: fast mode and initial pack/unpack implementation
- `xz2`: LZMA2 max mode
- `brotli`: text candidates
- `rayon` or a bounded worker pool: block-level parallelism
- `aes-gcm`, `argon2`, and `zeroize`: optional encryption

Every dependency will be pinned by `Cargo.lock`. Native libraries, including a
future libzpaq integration, must be vendored or fetched reproducibly with
checksums. MaxPack will not invoke compressors through a shell. An optional
external tool integration, if ever added, must use an argument-vector process
API, pipe data through standard I/O, be disabled by default, and report its
version in the archive metadata.

## 3. High-level data flow

```text
input paths
    |
    v
[scanner + metadata capture]
    |
    v
[magic detection + entropy sampling + similarity features]
    |
    v
[global CDC planner + BLAKE3 deduplication]
    |
    v
[reversible container transform candidates]
    |
    v
[BCJ / delta / column split candidates]
    |
    v
[solid-group planner + codec dispatcher]
    |
    v
[bounded parallel compression]
    |
    v
[optional AES-256-GCM]
    |
    v
[optional Reed-Solomon parity]
    |
    v
[transactional MXP writer + verification]
```

Analysis and deduplication describe the logical input before any compression.
Later transforms change only the stored representation. The manifest always
describes how to reconstruct the original logical byte stream.

## 4. Scan and analysis

### 4.1 Filesystem walk

The scanner performs a non-following recursive walk. It records:

- regular files, directories, symlinks, and supported special metadata;
- empty directories;
- hardlink identity;
- sparse extents where the operating system exposes them;
- byte size, modification time, mode/permissions, and platform attributes;
- a normalized UTF-8 archive path plus the original platform path encoding
  when lossless representation requires it.

Symlinks are archived as links and are never followed by default. A dangling
symlink is valid input. Device nodes, sockets, and named pipes are rejected by
default and require an explicit future policy because recreating them has
security consequences.

Hardlinks are identified by `(device, inode)` on Unix and stable file identity
on Windows. The first occurrence owns the data recipe; later occurrences point
to that entry. Identity tables are bounded and may spill compact records to a
temporary metadata database.

Sparse files are read by allocated extents where supported. Holes are encoded
as logical zero runs rather than materialized. On a filesystem without sparse
APIs, MaxPack remains correct but may read zeros normally.

### 4.2 Type detection

Dispatch uses a bounded magic-byte detector, container parsing, and lightweight
structural probes. Extensions are hints only. Conflicting extension and magic
are reported and magic wins.

The first approximately 64 KiB is sampled for:

- Shannon entropy in bits per byte;
- zero/repeated-byte runs;
- UTF-8/text likelihood;
- numeric stride and delta characteristics;
- executable architecture markers;
- container signatures;
- min-hash features for later solid grouping.

Entropy is advisory, not a correctness boundary. A value near 8 bits/byte
reduces the codec trial budget and prioritizes container recompression or
`store`; it does not bypass integrity checks.

### 4.3 Stable-input contract

Packing uses a planning pass and a writing pass. Between them MaxPack compares
file identity, size, and high-resolution modification metadata, and it verifies
the planned BLAKE3 while reading the second pass. If an input changes, packing
aborts rather than producing an internally consistent archive of mixed
versions.

The planning pass also finalizes transform recipes, solid-block membership, and
logical offsets. Expensive transforms may therefore run twice: once to prove
and size the representation, and once to emit it. Small recipes and compressed
metadata pages may spill to temporary metadata files, but input payloads and
whole transformed streams do not. The writing pass must reproduce each planned
component digest or abort.

## 5. Global content-defined deduplication

Deduplication runs before compression across all regular-file logical streams.

### 5.1 Chunking

Version 1 uses a deterministic Gear rolling hash with format-versioned gear
table and boundary rules. The user selects an average target size, constrained
to a safe range such as 8 KiB through 64 KiB. Minimum and maximum sizes are
derived from the target and stored in the archive header.

A typical policy is:

```text
min = average / 4
boundary when (gear_hash & mask) == pattern
max = average * 8
```

The exact mask, pattern, seed/table identifier, and limits are serialized so
future readers do not depend on current defaults.

### 5.2 Identity and collision handling

The primary chunk key is BLAKE3-256 plus uncompressed length. A repeated key is
treated as a candidate match. Before dropping a duplicate during the writing
pass, MaxPack performs byte equality when both sources are available, or
compares a secondary SHA-256 digest. This makes a hash collision a detected
error rather than silent data substitution.

The global table stores compact keys and chunk ordinals. Memory use is charged
to the configured budget. When necessary, sorted runs spill to a temporary
metadata store; input payloads are not unpacked or copied wholesale to disk.
Temporary metadata is deleted on clean exit and is safe to discard after a
crash.

### 5.3 Interaction with transformed containers

Deduplication is planned on original bytes, as required. A supported container
may later be represented by a file-scoped reconstruction object. In that case:

- whole-file duplicates share the same reconstruction object;
- decoded streams and reconstruction side information are chunked and
  deduplicated globally as storage components;
- partial dedup references to the original compressed bitstream are used only
  if ordinary storage wins the cost comparison.

This prevents the architecture from claiming both full arbitrary bitstream
deduplication and a representation that no longer stores that bitstream.

## 6. Exact container recompression

Container recompression is a reversible transform, not a decode/re-encode
shortcut. Saving nominal encoder settings alone is insufficient to reproduce
many Deflate or JPEG streams because encoder decisions and implementations
differ.

Every transform implements this interface:

```text
probe(input) -> unsupported | candidate
encode(input) -> transformed_payload + reconstruction_recipe
restore(payload, recipe) -> exact_original_bytes
```

The candidate is accepted only when all of the following hold:

1. The parser accepts the complete relevant structure with bounded resource
   usage.
2. Restoration reproduces the original BLAKE3 and SHA-256.
3. The transformed payload plus recipe and framing is smaller than the normal
   pipeline by a configured minimum gain.
4. The transform version is recorded and supported by the reader.

Otherwise MaxPack falls back to normal CDC plus codec dispatch.

### 6.1 Deflate-family containers

ZIP, gzip, PNG, docx, xlsx, apk, and jar support is built around a lossless
Deflate bitstream representation. The transform stores:

- the decoded raw stream;
- a compact reconstruction recipe describing original block boundaries,
  block types, Huffman trees, token choices, padding bits, checksums, and
  wrapper/container bytes;
- opaque byte ranges not owned by a supported stream.

The raw stream and recipe are compressed separately with suitable codecs.
Archive entry ordering, timestamps, comments, extra fields, central-directory
layout, data descriptors, signatures, and trailing bytes are preserved.
Unsupported encryption, ambiguous overlap, malformed-but-tolerated structures,
or an unrepresentable Deflate stream trigger fallback.

### 6.2 JPEG

JPEG transformation requires a library/implementation that explicitly supports
lossless reconstruction of the original JPEG byte stream, such as the
reversible JPEG mode of an audited JPEG XL or Brunsli implementation. It must
preserve marker ordering, tables, scans, metadata, padding, restart markers,
and entropy-coded choices. Pixel equality alone is not sufficient. Unsupported
JPEG modes fall back.

### 6.3 PDF

The PDF transform parses bounded object and stream structure, extracts only
supported Flate streams, and preserves all non-stream syntax and byte ranges in
the reconstruction recipe. PDFs with unsupported encryption, ambiguous
incremental updates, malformed cross-reference behavior, or a failed exact
round trip fall back.

### 6.4 WAV and AIFF

Supported uncompressed PCM audio payloads may be encoded as FLAC while the
container structure, chunk ordering, padding, metadata, and original sample
bytes are described by a reconstruction recipe. Floating-point, unusual
endianness, unsupported codecs, or non-canonical chunks fall back unless an
exact tested mapping exists. TAK/OptimFROG can be evaluated later but is not a
portable version-1 dependency.

## 7. Reversible preprocessing filters

Filters are selected by structural evidence and trial compression. Each filter
has a versioned inverse and bounded-memory streaming implementation.

- BCJ/BCJ2: x86, ARM64, and RISC-V executable code where architecture and
  executable ranges are known.
- Delta: numeric arrays, PCM-like data, and uncompressed pixel rows with an
  explicit element width, signedness, stride, and reset rule.
- Column split: validated CSV/log-like records and supported columnar layouts.
  CSV dialect, escaping, row boundaries, and invalid rows must be reversible.
- Identity: always available and used when a filter does not beat its overhead.

Parquet is already a structured, often compressed container. It receives a
format-aware candidate only when the implementation can reconstruct every byte;
otherwise it is treated as an ordinary high-entropy file.

The dispatcher samples candidates, adds filter metadata overhead, and selects
the smallest projected result within CPU and memory limits. No heuristic
selection affects correctness.

## 8. Solid grouping and codec dispatch

Logical storage components are sorted into solid groups by:

1. transform/filter compatibility;
2. detected content class;
3. min-hash similarity;
4. stable archive path as a deterministic tie-breaker.

The user controls target solid-block size. Blocks are independent recovery and
parallelism units. A larger block improves long-range matching but increases
random-access cost, damage radius, and memory use. Chunk recipes point to block
ordinal plus offset in the uncompressed block.

### 8.1 Modes

| Mode | Default candidate | Policy |
|---|---|---|
| `--fast` | zstd level 19, long distance matching up to window log 31 | Bounded by memory budget; reduce window with a reported warning if required |
| `--max` | LZMA2/xz `-9e` | Default; dictionary chosen from block size and memory budget, up to roughly 1–1.5 GiB |
| `--extreme` | ZPAQ method 5 / audited PAQ-like CM | Optional final phase; explicit time and memory warning |
| text candidate | Brotli with a versioned static/custom dictionary or future PPM/CM | Chosen only after sampled cost comparison |
| incompressible | store | Avoids wasted CPU and expansion beyond framing |

The exact codec identifier, library-compatible parameter set, dictionary
identifier, uncompressed length, and compressed length are stored per block.
Readers never infer parameters from current defaults.

Long-range matching is enabled when a codec supports it and the memory budget
permits it. MaxPack does not silently exceed `--memory`; it lowers concurrency,
dictionary/window size, or solid-block size and reports the effective plan.

### 8.2 Parallelism and memory accounting

A central budget manager reserves memory before starting a task. Each worker
declares estimated encoder, decoder, input, and output buffers. The scheduler
runs only the number of blocks that fit both `--threads` and `--memory`.
Completed blocks are emitted in ordinal order using a bounded reorder queue, so
deterministic mode produces identical archives for identical inputs.

## 9. MXP version-1 format

All integers use little-endian encoding. Lengths and offsets are unsigned
64-bit values but are validated against configurable reader limits and checked
arithmetic. Metadata uses a deterministic binary schema, not native Rust
serialization layout.

```text
+----------------------+ 0
| fixed superblock     |
+----------------------+
| metadata manifest    | paths, file recipes, hashes, transforms
+----------------------+
| chunk index pages    | chunk IDs -> block ordinal + logical offset
+----------------------+
| data block frames    | compressed, then optionally encrypted
+----------------------+
| optional RS frames   | parity over final stored data shards
+----------------------+
| block directory      | ordinal -> physical offset/length
+----------------------+
| commit footer        | archive hashes, previous footer, commit marker
+----------------------+ EOF
```

This satisfies the required logical order of header, index, data, and footer.
The index uses block ordinals rather than physical data offsets, so it can be
written before compressed block sizes are known. The footer's block directory
resolves ordinals to physical offsets.

Compressed manifest and index pages are finalized during planning, with bounded
pages optionally spilled as metadata. Their exact lengths are therefore known
before the superblock is emitted; the writer does not need an unbounded
in-memory index or a visible partially backpatched header.

### 9.1 Superblock

The fixed superblock contains:

- 8-byte magic (`MXPACK` plus format discriminator);
- major and minor format versions;
- feature flags and required-reader capabilities;
- archive UUID;
- manifest and index lengths;
- CDC parameters;
- declared logical sizes and entry counts;
- encryption/KDF descriptor when enabled;
- a checksum over the fixed superblock.

Unknown required features cause a clean error. Unknown optional metadata can be
skipped by length.

### 9.2 Manifest

The separately compressed manifest supports `maxpack list` without decoding
data blocks. It stores:

- normalized relative paths and entry types;
- directory structure and portable metadata;
- platform-specific metadata in namespaced records;
- file BLAKE3 and SHA-256;
- ordered reconstruction recipes: chunk reference, zero run, hardlink,
  transform object, or inline tiny data;
- transform/filter versions and exact inverse parameters.

Paths are prefix-compressed within bounded pages. Individual pages have length
limits and checksums so a corrupt length cannot allocate unbounded memory.

### 9.3 Chunk index

The index is paged and separately compressed. Entries are sorted by BLAKE3 and
contain chunk length, storage block ordinal, logical block offset, and flags.
Pages have min/max keys for binary search. Listing needs only the manifest;
selective extraction loads relevant index pages.

### 9.4 Data frames

Each frame has a small authenticated header:

```text
frame_magic
frame_type
flags
header_length
payload_length
logical_length
ordinal
codec_id + codec_parameters
payload_checksum or AEAD tag
```

Decoders enforce configured maxima before allocation or decompression. A block
must produce exactly its declared logical length and checksum.

### 9.5 Footer and transactional commit

Packing writes to a sibling temporary file with a random, non-secret name. It
flushes all frames, writes the block directory, then writes a fixed-size commit
footer last. The footer contains:

- footer magic and version;
- offsets and lengths of all top-level regions;
- BLAKE3 and SHA-256 of the archive domain preceding the footer;
- a hash of canonical manifest file hashes;
- optional previous committed-footer offset for future append support;
- a footer checksum and commit marker.

The file is flushed and atomically renamed to the requested destination only
after the footer is durable. By default an existing destination is not
overwritten without explicit consent. Readers scan a bounded tail region for
the last valid committed footer and ignore an incomplete tail. Recovery from a
truncated data region is limited to listing intact metadata unless recovery
records can reconstruct the missing frames.

## 10. Encryption and recovery records

Encryption is optional and happens after compression.

- Cipher: AES-256-GCM from a maintained cryptographic crate.
- Password KDF: Argon2id with random salt and serialized parameters.
- KDF defaults are selected from the user's memory budget and have enforced
  minimums; weak settings require an explicit unsafe override.
- Each encrypted frame uses a unique nonce derived with a standard KDF from a
  random archive key, archive UUID, region type, and frame ordinal.
- Frame headers and archive identity are authenticated as associated data.
- Key material and passwords are zeroized where practical and never logged.

The archive key is randomly generated and wrapped by a password-derived key,
allowing future recipient/key-slot support without re-encrypting all data.
Metadata encryption is an explicit option; the superblock necessarily exposes
format/KDF information but not filenames.

Reed-Solomon parity, when enabled, is computed over fixed-size shards of the
final compressed/encrypted representation. Recovery occurs before AEAD and
content-hash validation. Parity never replaces integrity authentication.

## 11. Extraction security model

Archives are adversarial input. Before any filesystem side effect, the reader:

1. verifies the superblock/footer and configured size/count limits;
2. validates region arithmetic, non-overlap rules, frame lengths, and codec IDs;
3. normalizes every path as a relative archive path;
4. rejects absolute paths, drive/UNC prefixes, NULs, `..`, and platform
   equivalent traversal;
5. resolves the destination and checks that every created parent remains below
   it;
6. refuses to traverse symlinks or reparse points created earlier in the same
   extraction;
7. writes regular files with create-new semantics to temporary siblings, then
   applies metadata and renames;
8. creates symlinks and hardlinks in a separate final pass under an explicit
   policy.

On platforms that support it, extraction uses directory handles and
no-follow/open-beneath primitives to reduce time-of-check/time-of-use races.
Portable fallback performs repeated canonical-parent checks and fails closed.

Reader limits cover entry count, path length, nesting depth, manifest size,
block expansion ratio, total logical output, codec memory, transform recursion,
and parsing work. Errors contain archive-relative context but no secrets,
passwords, keys, or unnecessary host filesystem paths.

## 12. Integrity and verification

Each file has BLAKE3 and SHA-256 in the manifest. Blocks and metadata pages have
checksums or AEAD tags. The footer authenticates the complete committed archive
domain.

Commands behave as follows:

- `pack --verify`: after commit to the temporary file, stream-decodes every
  logical entry into hash sinks, verifies metadata recipes, compares both file
  hashes, validates the archive hash, and only then renames the file.
- `test`: performs the same decode and integrity work without writing outputs.
- `unpack`: verifies each block before exposing its reconstructed file and
  verifies the completed file before final rename.
- `list`: verifies structural metadata and its checksum/authentication but does
  not claim that data blocks are healthy.

Verification does not need to hold whole files in memory; “unpack in memory”
means decode through bounded buffers into hash sinks.

## 13. CLI and operational behavior

Initial CLI:

```text
maxpack pack <input...> -o archive.mxp [--fast|--max|--extreme]
             [--verify] [--threads N] [--memory 8G]
maxpack unpack archive.mxp -d <directory>
maxpack list archive.mxp
maxpack test archive.mxp
maxpack analyze <path>
maxpack bench <path>
```

`--max` is the default. Mutually exclusive modes are enforced by `clap`.
Human progress output includes stage, bytes processed, logical and stored
sizes, current ratio, throughput, ETA, worker utilization, and effective memory
plan. Machine-readable JSON progress/result output will also be supported.

Ctrl+C sets a cancellation token. Workers stop at safe boundaries, secrets and
buffers are dropped, temporary output remains uncommitted, and the final
destination is untouched. A second interrupt may terminate immediately.

`analyze` reports estimates and confidence bands, not guarantees. It identifies
high-entropy input, expected transform support, dedup opportunity, projected
memory, and sample-derived codec results. `bench` uses isolated modes, verifies
every result, and reports ratio, wall time, CPU time, peak resident memory, and
effective parameters.

## 14. Proposed crate/module layout

```text
maxpack/
├── Cargo.toml
├── crates/
│   ├── maxpack-cli/       command parsing, progress, cancellation
│   ├── maxpack-core/      orchestration, budgets, errors
│   ├── maxpack-format/    MXP parser/writer and versioned schemas
│   ├── maxpack-scan/      filesystem metadata and magic analysis
│   ├── maxpack-dedup/     Gear CDC and global chunk index
│   ├── maxpack-codecs/    zstd, LZMA2, Brotli, store, extreme
│   ├── maxpack-filters/   BCJ, delta, column transforms
│   ├── maxpack-recomp/    exact container transforms
│   ├── maxpack-crypto/    Argon2id, AES-GCM, key handling
│   └── maxpack-recovery/  Reed-Solomon records
├── fuzz/
├── tests/
│   ├── corpora/
│   └── integration/
└── benches/
```

`maxpack-format` and inverse transforms avoid filesystem access. Extraction
policy lives above the parser, which makes the byte parser fuzzable without
granting it write capability.

## 15. Testing and benchmark plan

### 15.1 Correctness

- Unit tests for varints/lengths, frame parsing, checksums, CDC boundary
  stability, budget accounting, every filter inverse, and footer recovery.
- Property tests generate arbitrary byte streams, directory recipes, chunk
  boundaries, Unicode names, metadata, and corruption; successful pack/unpack
  must be byte-equal.
- Integration tests cover zero-byte files, empty directories, duplicate and
  hardlinked files, dangling symlinks, sparse files, emoji/Unicode names,
  paths longer than 260 characters where the platform permits them, files over
  4 GiB using sparse fixtures, cancellation, and input mutation.
- Container-transform golden tests compare the restored complete source bytes,
  not decoded media.
- Every accepted transform is immediately inverse-tested during development;
  production acceptance also uses the source digest.

### 15.2 Adversarial testing

`cargo-fuzz` targets the superblock, manifest, chunk index, footer discovery,
data frames, reconstruction recipes, and extraction path planner. Seed corpora
include truncated, overlapping, checksum-corrupt, deeply nested, oversized,
and unknown-feature archives.

Security regression cases include:

- `../`, absolute, drive-relative, UNC, alternate-separator, Unicode-confusable,
  and NUL-containing paths;
- symlink/reparse-point escape chains;
- integer overflow and allocation bombs;
- extreme decompression ratios and cyclic recipes;
- forged hardlink targets and duplicate output paths;
- AEAD nonce/tag corruption and wrong passwords.

No fuzz target receives arbitrary host filesystem write access. Filesystem
extraction tests run inside a freshly created, resolved temporary directory.

### 15.3 Corpora and benchmarks

Silesia is the per-phase gate. enwik9, Calgary, source trees, photos, videos,
office documents, and sparse VM images form the broader suite. Download scripts
pin corpus URLs and SHA-256 values; copyrighted corpora are not silently
vendored.

README results compare zip, 7z, xz, zstd `-19`, and zpaq on the same hardware
and tool versions. The table reports compressed bytes, ratio, pack time, unpack
time, and peak memory. Runs include warmup, repeated samples, and exact command
lines. A result is published only after round-trip verification.

## 16. Delivery phases and gates

### Phase 1: safe base format

- Workspace and CLI.
- Streaming zstd/store pack, unpack, list, and test.
- Version-1 framing, manifest, footer, file hashes, transactional writer.
- Files, directories, safe relative paths, portable basic metadata.
- `--verify`, cancellation, progress, property tests, fuzz harness.
- Silesia ratio/time baseline.

Gate: all supported entries round-trip, malicious paths are rejected, fuzzing
has no panic or out-of-root write, and Silesia results are recorded.

### Phase 2: global deduplication

- Versioned Gear CDC and BLAKE3/SHA-256 collision defense.
- Cross-file global index, hardlinks, sparse runs, memory-bounded spill.
- Dedup analysis report and tests.
- Updated Silesia and duplicate-tree measurements.

### Phase 3: dispatcher and filters

- Magic/entropy/similarity analysis.
- Solid grouping, block-level parallelism, memory scheduler.
- zstd fast, LZMA2 max, Brotli/text, store dispatch.
- Reversible BCJ and delta first; column transforms only with proven parsers.
- Updated Silesia results and per-class dispatch report.

### Phase 4: exact container recompression

- Deflate-family reconstruction format first.
- Then JPEG, PDF, and PCM audio behind independent capability flags.
- Mandatory exact-byte golden corpora and automatic fallback.
- Updated mixed-real-world and Silesia results.

### Phase 5: extreme mode

- Audited, reproducible ZPAQ/CM integration.
- Explicit resource estimate and warning.
- Recovery records and optional GUI may follow without changing core format
  semantics.
- Final comparative benchmark matrix.

Each phase includes tests and a ratio/time/memory measurement before work moves
to the next phase.

## 17. Decisions requiring approval

Implementation should begin only after approval of these choices:

1. Rust workspace with a memory-safe, independently fuzzable format parser.
2. Two-pass packing so the compressed manifest/index precedes data blocks.
3. Block-ordinal index plus footer block directory for streaming writes.
4. Exact reconstruction recipes for container recompression; parameters alone
   are explicitly rejected as insufficient.
5. `--max` defaults to LZMA2, but dictionary size and parallelism always yield
   to the user memory budget.
6. Encryption and Reed-Solomon are format capabilities but not required for
   the phase-1 milestone.
7. Unsupported special filesystem objects and uncertain transforms fail
   closed rather than being approximated.
