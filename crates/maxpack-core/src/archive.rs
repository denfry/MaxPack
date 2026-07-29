use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use filetime::FileTime;
use maxpack_format::{
    BlockRecord, Codec, EntryKind, FOOTER_LEN, FOOTER_MAGIC, FRAME_HEADER_LEN, Footer, Manifest,
    ManifestEntry, SUPERBLOCK_LEN, Superblock, decode_block_directory, decode_manifest,
    read_footer, read_frame_header, read_superblock,
};
use sha2::{Digest, Sha256};
use tempfile::Builder;

use crate::path::{ensure_safe_parent, prepare_destination_root};
use crate::{
    CancellationToken, Error, IoResultExt, Phase, Progress, ProgressCallback, Result,
    validate_archive_path,
};

const BUFFER_SIZE: usize = 1024 * 1024;
const MAX_DIRECTORY_BYTES: u64 = 1024 * 1024 * 1024;
const FOOTER_SCAN_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct EntryInfo {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ArchiveInfo {
    pub path: PathBuf,
    pub entries: Vec<EntryInfo>,
    pub logical_bytes: u64,
    pub archive_bytes: u64,
    pub store_blocks: u64,
    pub zstd_blocks: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UnpackOptions;

#[derive(Clone, Debug)]
pub struct UnpackSummary {
    pub entries: u64,
    pub logical_bytes: u64,
    pub destination: PathBuf,
}

#[derive(Clone, Debug)]
pub struct TestSummary {
    pub files: u64,
    pub logical_bytes: u64,
}

pub struct Archive {
    path: PathBuf,
    file_len: u64,
    footer_offset: u64,
    superblock: Superblock,
    footer: Footer,
    manifest: Manifest,
    blocks: Vec<BlockRecord>,
}

impl Archive {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).at(path)?;
        let physical_len = file.metadata().at(path)?.len();
        let minimum = SUPERBLOCK_LEN
            .checked_add(FOOTER_LEN)
            .ok_or_else(|| Error::Integrity("archive size overflow".into()))?;
        if physical_len < minimum {
            return Err(Error::Integrity("archive is too short".into()));
        }
        let (footer_offset, footer) = find_committed_footer(&mut file, path, physical_len)?;
        let file_len = checked_end(footer_offset, FOOTER_LEN)?;

        file.seek(SeekFrom::Start(0)).at(path)?;
        let superblock = read_superblock(&mut file)?;

        validate_top_level(&superblock, &footer, footer_offset)?;
        if superblock.manifest_len > maxpack_format::MAX_MANIFEST_RAW {
            return Err(Error::Integrity(
                "compressed manifest exceeds safety limit".into(),
            ));
        }
        let manifest_end = checked_end(superblock.manifest_offset, superblock.manifest_len)?;
        if manifest_end > footer.block_directory_offset {
            return Err(Error::Integrity("manifest overlaps data regions".into()));
        }
        file.seek(SeekFrom::Start(superblock.manifest_offset))
            .at(path)?;
        let mut manifest_bytes = vec![
            0;
            usize::try_from(superblock.manifest_len).map_err(|_| {
                Error::Integrity("manifest length does not fit this platform".into())
            })?
        ];
        file.read_exact(&mut manifest_bytes).at(path)?;
        if *blake3::hash(&manifest_bytes).as_bytes() != footer.manifest_hash {
            return Err(Error::Integrity("manifest hash mismatch".into()));
        }
        let manifest = decode_manifest(&manifest_bytes, superblock.manifest_raw_len)?;

        if footer.block_directory_len > MAX_DIRECTORY_BYTES {
            return Err(Error::Integrity(
                "block directory exceeds safety limit".into(),
            ));
        }
        file.seek(SeekFrom::Start(footer.block_directory_offset))
            .at(path)?;
        let mut directory_bytes =
            vec![
                0;
                usize::try_from(footer.block_directory_len).map_err(|_| {
                    Error::Integrity("block-directory length does not fit this platform".into())
                })?
            ];
        file.read_exact(&mut directory_bytes).at(path)?;
        let blocks = decode_block_directory(&directory_bytes, footer.block_count)?;
        validate_manifest_and_blocks(&mut file, path, &superblock, &footer, &manifest, &blocks)?;

        Ok(Self {
            path: path.to_path_buf(),
            file_len,
            footer_offset,
            superblock,
            footer,
            manifest,
            blocks,
        })
    }

    pub fn info(&self) -> ArchiveInfo {
        ArchiveInfo {
            path: self.path.clone(),
            entries: self
                .manifest
                .entries
                .iter()
                .map(|entry| EntryInfo {
                    path: entry.path.clone(),
                    kind: entry.kind,
                    size: entry.size,
                })
                .collect(),
            logical_bytes: self.superblock.logical_size,
            archive_bytes: self.file_len,
            store_blocks: self
                .blocks
                .iter()
                .filter(|block| block.codec == Codec::Store)
                .count() as u64,
            zstd_blocks: self
                .blocks
                .iter()
                .filter(|block| block.codec == Codec::Zstd)
                .count() as u64,
        }
    }

    pub fn test(
        &self,
        cancellation: &CancellationToken,
        progress: &ProgressCallback,
    ) -> Result<TestSummary> {
        self.verify_archive_hash(cancellation)?;
        let mut processed = 0_u64;
        let mut files = 0_u64;
        for entry in &self.manifest.entries {
            cancellation.check()?;
            if entry.kind != EntryKind::File {
                continue;
            }
            self.decode_entry(entry, io::sink(), cancellation, &mut |count| {
                processed = processed.saturating_add(count);
                progress(Progress {
                    phase: Phase::Test,
                    processed,
                    total: self.superblock.logical_size,
                    stored: self.file_len,
                });
            })?;
            files += 1;
        }
        Ok(TestSummary {
            files,
            logical_bytes: processed,
        })
    }

    pub fn unpack(
        &self,
        destination: &Path,
        _options: &UnpackOptions,
        cancellation: &CancellationToken,
        progress: &ProgressCallback,
    ) -> Result<UnpackSummary> {
        let root = prepare_destination_root(destination)?;
        let mut relative_paths = Vec::with_capacity(self.manifest.entries.len());
        let mut platform_paths = HashSet::new();
        for entry in &self.manifest.entries {
            let relative = validate_archive_path(&entry.path)?;
            if !platform_paths.insert(platform_path_key(&relative)) {
                return Err(Error::Integrity(format!(
                    "archive paths collide on this platform: {}",
                    entry.path
                )));
            }
            relative_paths.push(relative);
        }

        for (entry, relative) in self.manifest.entries.iter().zip(&relative_paths) {
            if entry.kind != EntryKind::Directory {
                continue;
            }
            cancellation.check()?;
            let path = ensure_safe_parent(&root, relative)?;
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => {
                    return Err(Error::OutputExists(path));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&path).at(&path)?;
                }
                Err(source) => return Err(Error::Io { path, source }),
            }
        }

        let mut processed = 0_u64;
        for (entry, relative) in self.manifest.entries.iter().zip(&relative_paths) {
            if entry.kind != EntryKind::File {
                continue;
            }
            cancellation.check()?;
            let path = ensure_safe_parent(&root, relative)?;
            if fs::symlink_metadata(&path).is_ok() {
                return Err(Error::OutputExists(path));
            }
            let parent = path.parent().ok_or_else(|| Error::UnsafePath {
                path: entry.path.clone(),
                reason: "file has no safe parent",
            })?;
            let mut temporary = Builder::new()
                .prefix(".maxpack-extract-")
                .tempfile_in(parent)
                .at(parent)?;
            self.decode_entry(entry, temporary.as_file_mut(), cancellation, &mut |count| {
                processed = processed.saturating_add(count);
                progress(Progress {
                    phase: Phase::Unpack,
                    processed,
                    total: self.superblock.logical_size,
                    stored: self.file_len,
                });
            })?;
            temporary.as_file_mut().sync_all().at(temporary.path())?;
            temporary.persist_noclobber(&path).map_err(|error| {
                if error.error.kind() == io::ErrorKind::AlreadyExists {
                    Error::OutputExists(path.clone())
                } else {
                    Error::Io {
                        path: path.clone(),
                        source: error.error,
                    }
                }
            })?;
            apply_metadata(&path, entry)?;
        }

        for (entry, relative) in self.manifest.entries.iter().zip(&relative_paths) {
            if entry.kind != EntryKind::Symlink {
                continue;
            }
            cancellation.check()?;
            let path = ensure_safe_parent(&root, relative)?;
            if fs::symlink_metadata(&path).is_ok() {
                return Err(Error::OutputExists(path));
            }
            let target = entry
                .link_target
                .as_deref()
                .ok_or_else(|| Error::Integrity("symlink has no target".into()))?;
            validate_symlink_target(relative, target)?;
            create_symlink(target, &path, entry.attributes)?;
        }

        let mut directories: Vec<_> = self
            .manifest
            .entries
            .iter()
            .zip(&relative_paths)
            .filter(|(entry, _)| entry.kind == EntryKind::Directory)
            .collect();
        directories.sort_by_key(|(_, path)| std::cmp::Reverse(path.components().count()));
        for (entry, relative) in directories {
            apply_metadata(&root.join(relative), entry)?;
        }

        Ok(UnpackSummary {
            entries: self.manifest.entries.len() as u64,
            logical_bytes: processed,
            destination: root,
        })
    }

    fn decode_entry<W: Write>(
        &self,
        entry: &ManifestEntry,
        mut output: W,
        cancellation: &CancellationToken,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let ordinal = entry
            .block_ordinal
            .ok_or_else(|| Error::Integrity(format!("file {} has no block", entry.path)))?;
        let block = self
            .blocks
            .get(usize::try_from(ordinal).map_err(|_| {
                Error::Integrity(format!("block ordinal is too large for {}", entry.path))
            })?)
            .ok_or_else(|| Error::Integrity(format!("missing block for {}", entry.path)))?;
        let mut file = File::open(&self.path).at(&self.path)?;
        file.seek(SeekFrom::Start(block.frame_offset))
            .at(&self.path)?;
        let header = read_frame_header(&mut file)?;
        if header.ordinal != ordinal
            || header.logical_len != entry.size
            || header.payload_len != block.payload_len
            || header.codec != block.codec
            || header.content_blake3 != entry.blake3
        {
            return Err(Error::Integrity(format!(
                "data-frame metadata mismatch for {}",
                entry.path
            )));
        }

        let payload = file.take(header.payload_len);
        let reader: Box<dyn Read> = match header.codec {
            Codec::Store => Box::new(payload),
            Codec::Zstd => Box::new(
                zstd::stream::read::Decoder::new(payload)
                    .map_err(maxpack_format::FormatError::Io)?,
            ),
        };
        decode_and_hash(reader, &mut output, entry, cancellation, on_bytes)
    }

    fn verify_archive_hash(&self, cancellation: &CancellationToken) -> Result<()> {
        let mut file = File::open(&self.path).at(&self.path)?;
        let mut remaining = self.footer_offset;
        let mut buffer = vec![0; BUFFER_SIZE];
        let mut blake3 = blake3::Hasher::new();
        let mut sha256 = Sha256::new();
        while remaining > 0 {
            cancellation.check()?;
            let wanted = usize::try_from(remaining.min(BUFFER_SIZE as u64))
                .map_err(|_| Error::Integrity("hash length overflow".into()))?;
            let count = file.read(&mut buffer[..wanted]).at(&self.path)?;
            if count == 0 {
                return Err(Error::Integrity("archive truncated during hashing".into()));
            }
            blake3.update(&buffer[..count]);
            sha256.update(&buffer[..count]);
            remaining -= count as u64;
        }
        let actual_blake3 = *blake3.finalize().as_bytes();
        let actual_sha256: [u8; 32] = sha256.finalize().into();
        if actual_blake3 != self.footer.archive_blake3
            || actual_sha256 != self.footer.archive_sha256
        {
            return Err(Error::Integrity("whole-archive hash mismatch".into()));
        }
        Ok(())
    }
}

fn find_committed_footer(file: &mut File, path: &Path, file_len: u64) -> Result<(u64, Footer)> {
    let scan_start = file_len.saturating_sub(FOOTER_SCAN_BYTES);
    let scan_len = file_len - scan_start;
    let mut tail = vec![
        0;
        usize::try_from(scan_len).map_err(|_| {
            Error::Integrity("footer scan length does not fit this platform".into())
        })?
    ];
    file.seek(SeekFrom::Start(scan_start)).at(path)?;
    file.read_exact(&mut tail).at(path)?;
    if tail.len() < FOOTER_LEN as usize {
        return Err(Error::Integrity("no complete commit footer found".into()));
    }

    for index in (0..=tail.len() - FOOTER_LEN as usize).rev() {
        if tail[index..index + FOOTER_MAGIC.len()] != FOOTER_MAGIC {
            continue;
        }
        let end = index + FOOTER_LEN as usize;
        if let Ok(footer) = read_footer(&tail[index..end]) {
            return Ok((scan_start + index as u64, footer));
        }
    }
    Err(Error::Integrity(
        "no valid commit footer in bounded tail scan".into(),
    ))
}

fn validate_top_level(superblock: &Superblock, footer: &Footer, footer_offset: u64) -> Result<()> {
    if superblock.flags != 0 {
        return Err(Error::Integrity("unsupported superblock flags".into()));
    }
    if superblock.manifest_offset != SUPERBLOCK_LEN {
        return Err(Error::Integrity("unexpected manifest offset".into()));
    }
    if superblock.index_offset != checked_end(superblock.manifest_offset, superblock.manifest_len)?
        || superblock.index_len != 0
        || superblock.data_offset != superblock.index_offset
    {
        return Err(Error::Integrity("invalid phase-1 region layout".into()));
    }
    let directory_end = checked_end(footer.block_directory_offset, footer.block_directory_len)?;
    if footer.block_directory_offset < superblock.data_offset || directory_end != footer_offset {
        return Err(Error::Integrity(
            "block directory is outside committed archive domain".into(),
        ));
    }
    if footer.block_count > superblock.entry_count {
        return Err(Error::Integrity("more blocks than entries".into()));
    }
    Ok(())
}

fn validate_manifest_and_blocks(
    file: &mut File,
    path: &Path,
    superblock: &Superblock,
    footer: &Footer,
    manifest: &Manifest,
    blocks: &[BlockRecord],
) -> Result<()> {
    if manifest.entries.len() as u64 != superblock.entry_count
        || blocks.len() as u64 != footer.block_count
    {
        return Err(Error::Integrity("entry/block count mismatch".into()));
    }
    let logical_size = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .try_fold(0_u64, |sum, entry| sum.checked_add(entry.size))
        .ok_or_else(|| Error::Integrity("logical size overflow".into()))?;
    if logical_size != superblock.logical_size {
        return Err(Error::Integrity("logical size mismatch".into()));
    }

    let mut paths = HashSet::new();
    let mut used_blocks = HashSet::new();
    for entry in &manifest.entries {
        validate_archive_path(&entry.path)?;
        if !paths.insert(&entry.path) {
            return Err(Error::Integrity(format!(
                "duplicate archive path: {}",
                entry.path
            )));
        }
        if let Some(ordinal) = entry.block_ordinal
            && !used_blocks.insert(ordinal)
        {
            return Err(Error::Integrity("block referenced more than once".into()));
        }
    }
    if used_blocks.len() != blocks.len() {
        return Err(Error::Integrity("unreferenced data block".into()));
    }

    let mut previous_end = superblock.data_offset;
    for (index, block) in blocks.iter().enumerate() {
        if block.ordinal != index as u64 {
            return Err(Error::Integrity("non-canonical block ordinal".into()));
        }
        if block.frame_offset < previous_end {
            return Err(Error::Integrity(
                "overlapping or unordered data frames".into(),
            ));
        }
        let payload_offset = checked_end(block.frame_offset, FRAME_HEADER_LEN)?;
        let frame_end = checked_end(payload_offset, block.payload_len)?;
        if frame_end > footer.block_directory_offset {
            return Err(Error::Integrity("data frame exceeds data region".into()));
        }
        file.seek(SeekFrom::Start(block.frame_offset)).at(path)?;
        let header = read_frame_header(&mut *file)?;
        if header.ordinal != block.ordinal
            || header.logical_len != block.logical_len
            || header.payload_len != block.payload_len
            || header.codec != block.codec
            || header.content_blake3 != block.content_blake3
        {
            return Err(Error::Integrity("frame/directory mismatch".into()));
        }
        previous_end = frame_end;
    }
    if previous_end != footer.block_directory_offset && !blocks.is_empty() {
        return Err(Error::Integrity("gap after final data frame".into()));
    }
    if blocks.is_empty() && superblock.data_offset != footer.block_directory_offset {
        return Err(Error::Integrity("unexpected empty data region".into()));
    }
    Ok(())
}

fn decode_and_hash<R: Read, W: Write>(
    mut reader: R,
    mut output: W,
    entry: &ManifestEntry,
    cancellation: &CancellationToken,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut logical_len = 0_u64;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    loop {
        cancellation.check()?;
        let count = reader.read(&mut buffer).map_err(|source| Error::Io {
            path: PathBuf::from(format!("<archive:{}>", entry.path)),
            source,
        })?;
        if count == 0 {
            break;
        }
        logical_len = logical_len
            .checked_add(count as u64)
            .ok_or_else(|| Error::Integrity("decoded size overflow".into()))?;
        if logical_len > entry.size {
            return Err(Error::Integrity(format!(
                "decoded size exceeds declaration for {}",
                entry.path
            )));
        }
        blake3.update(&buffer[..count]);
        sha256.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|source| Error::Io {
                path: PathBuf::from(format!("<output:{}>", entry.path)),
                source,
            })?;
        on_bytes(count as u64);
    }
    let actual_blake3 = *blake3.finalize().as_bytes();
    let actual_sha256: [u8; 32] = sha256.finalize().into();
    if logical_len != entry.size || actual_blake3 != entry.blake3 || actual_sha256 != entry.sha256 {
        return Err(Error::Integrity(format!(
            "file hash or size mismatch for {}",
            entry.path
        )));
    }
    Ok(())
}

fn checked_end(offset: u64, length: u64) -> Result<u64> {
    offset
        .checked_add(length)
        .ok_or_else(|| Error::Integrity("archive region offset overflow".into()))
}

fn apply_metadata(path: &Path, entry: &ManifestEntry) -> Result<()> {
    let mtime = FileTime::from_unix_time(entry.mtime_secs, entry.mtime_nanos);
    filetime::set_file_mtime(path, mtime).at(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(entry.mode)).at(path)?;
    }
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(path).at(path)?.permissions();
        permissions.set_readonly(entry.attributes & 1 != 0);
        fs::set_permissions(path, permissions).at(path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &str, path: &Path, _attributes: u32) -> Result<()> {
    std::os::unix::fs::symlink(target, path).at(path)
}

#[cfg(windows)]
fn create_symlink(target: &str, path: &Path, attributes: u32) -> Result<()> {
    if attributes & maxpack_format::ATTRIBUTE_SYMLINK_DIRECTORY != 0 {
        std::os::windows::fs::symlink_dir(target, path).at(path)
    } else {
        std::os::windows::fs::symlink_file(target, path).at(path)
    }
}

#[cfg(not(any(unix, windows)))]
fn create_symlink(_target: &str, path: &Path, _attributes: u32) -> Result<()> {
    Err(Error::InvalidInput(format!(
        "symlink extraction is unsupported on this platform: {}",
        path.display()
    )))
}

fn validate_symlink_target(link_path: &Path, target: &str) -> Result<()> {
    if target.is_empty() || target.contains('\0') {
        return Err(Error::UnsafePath {
            path: link_path.display().to_string(),
            reason: "symlink target is empty or contains NUL",
        });
    }
    let target_path = Path::new(target);
    if target_path.is_absolute() || target.starts_with('\\') {
        return Err(Error::UnsafePath {
            path: link_path.display().to_string(),
            reason: "absolute symlink targets are disabled",
        });
    }
    #[cfg(windows)]
    if target.len() >= 2 && target.as_bytes()[1] == b':' {
        return Err(Error::UnsafePath {
            path: link_path.display().to_string(),
            reason: "drive-prefixed symlink targets are disabled",
        });
    }

    let mut depth = link_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
        .count();
    for component in target_path.components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => depth += 1,
            std::path::Component::ParentDir if depth > 0 => depth -= 1,
            std::path::Component::ParentDir => {
                return Err(Error::UnsafePath {
                    path: link_path.display().to_string(),
                    reason: "symlink target escapes extraction root",
                });
            }
            _ => {
                return Err(Error::UnsafePath {
                    path: link_path.display().to_string(),
                    reason: "unsupported symlink target prefix",
                });
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn platform_path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

#[cfg(not(windows))]
fn platform_path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
