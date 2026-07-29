# Security policy

MaxPack treats every archive as untrusted input. Vulnerabilities involving
memory safety, arbitrary file writes, path traversal, symlink escapes,
decompression bombs, parser panics or integrity bypasses are security issues.

## Reporting a vulnerability

Do not open a public issue for a suspected vulnerability.

Use the repository's **Security → Report a vulnerability** workflow to create a
private GitHub security advisory. Include:

- affected commit or release;
- operating system and filesystem;
- minimal reproducer or malformed archive, if safe to share;
- expected and observed behavior;
- impact and any known workaround.

Avoid including credentials, personal data or unrelated machine details.

## Supported versions

Until the first stable release, only the latest commit on `main` receives
security fixes. The archive format is experimental and must not be the only copy
of important data.

## Security expectations

- Archive paths are relative UTF-8 paths and cannot contain traversal.
- Regular files are decoded into temporary siblings and renamed only after
  integrity verification.
- Symlinks are created after regular files and unsafe link targets fail closed.
- Parser lengths and offsets use checked arithmetic and bounded allocations.
- No compression checksum is treated as authentication. Authenticated
  encryption is planned for a later format capability.
