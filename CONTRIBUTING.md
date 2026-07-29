# Contributing to MaxPack

Thank you for helping make MaxPack safer and more effective.

## Before opening a pull request

1. Discuss format changes in an issue before implementation.
2. Keep untrusted archive parsing independent from filesystem writes.
3. Add a round-trip test for every new transform.
4. Add a malformed-input regression test for parser or extraction changes.
5. Run the complete quality gate:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --manifest-path fuzz/Cargo.toml
```

## Correctness rules

- Lossless means byte-for-byte reconstruction, not semantic or visual equality.
- Uncertain transforms must fall back to the identity pipeline.
- All sizes, offsets and allocation limits from an archive are untrusted.
- Extraction paths must remain below the selected destination.
- Never add secrets, downloaded corpora, generated archives or build output.

Use Conventional Commits where practical, for example:

```text
feat(dedup): add deterministic Gear chunk boundaries
fix(format): reject overflowing frame ranges
test(extract): cover symlink parent replacement
```

Format behavior and security decisions should be reflected in
`ARCHITECTURE.md`.
