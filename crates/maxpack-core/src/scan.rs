use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use filetime::FileTime;
use maxpack_format::{EntryKind, Manifest, ManifestEntry};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{CancellationToken, Error, IoResultExt, Phase, Progress, ProgressCallback, Result};

const BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct PlannedEntry {
    pub source: PathBuf,
    pub manifest: ManifestEntry,
}

#[derive(Debug)]
pub(crate) struct ScanPlan {
    pub entries: Vec<PlannedEntry>,
    pub manifest: Manifest,
    pub logical_size: u64,
}

pub(crate) fn scan_inputs(
    inputs: &[PathBuf],
    cancellation: &CancellationToken,
    progress: &ProgressCallback,
) -> Result<ScanPlan> {
    if inputs.is_empty() {
        return Err(Error::InvalidInput("at least one input is required".into()));
    }

    let mut candidates = Vec::new();
    let mut names = HashSet::new();
    let mut total = 0_u64;

    for input in inputs {
        cancellation.check()?;
        let metadata = fs::symlink_metadata(input).at(input)?;
        let root_name = input
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "input must have a UTF-8 file name: {}",
                    input.display()
                ))
            })?
            .to_owned();

        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            for item in WalkDir::new(input)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
            {
                cancellation.check()?;
                let item = item.map_err(|error| Error::InvalidInput(error.to_string()))?;
                let source = item.path().to_path_buf();
                let item_metadata = fs::symlink_metadata(&source).at(&source)?;
                let relative = source.strip_prefix(input).map_err(|_| {
                    Error::InvalidInput(format!("failed to relativize {}", source.display()))
                })?;
                let archive_path = if relative.as_os_str().is_empty() {
                    root_name.clone()
                } else {
                    format!("{root_name}/{}", path_to_archive(relative)?)
                };
                if item_metadata.is_file() {
                    total = total
                        .checked_add(item_metadata.len())
                        .ok_or_else(|| Error::InvalidInput("total input size overflow".into()))?;
                }
                insert_candidate(
                    &mut candidates,
                    &mut names,
                    source,
                    archive_path,
                    item_metadata,
                )?;
            }
        } else {
            if metadata.is_file() {
                total = total
                    .checked_add(metadata.len())
                    .ok_or_else(|| Error::InvalidInput("total input size overflow".into()))?;
            }
            insert_candidate(
                &mut candidates,
                &mut names,
                input.clone(),
                root_name,
                metadata,
            )?;
        }
    }

    let mut processed = 0_u64;
    let mut planned = Vec::with_capacity(candidates.len());
    for mut entry in candidates {
        cancellation.check()?;
        if entry.manifest.kind == EntryKind::File {
            let (blake3, sha256) = hash_file(&entry.source, cancellation, &mut |bytes| {
                processed = processed.saturating_add(bytes);
                progress(Progress {
                    phase: Phase::Scan,
                    processed,
                    total,
                    stored: 0,
                });
            })?;
            entry.manifest.blake3 = blake3;
            entry.manifest.sha256 = sha256;
        }
        planned.push(entry);
    }

    let mut ordinal = 0_u64;
    for entry in &mut planned {
        if entry.manifest.kind == EntryKind::File {
            entry.manifest.block_ordinal = Some(ordinal);
            ordinal += 1;
        }
    }

    let manifest = Manifest {
        entries: planned.iter().map(|entry| entry.manifest.clone()).collect(),
    };
    Ok(ScanPlan {
        entries: planned,
        manifest,
        logical_size: total,
    })
}

fn insert_candidate(
    candidates: &mut Vec<PlannedEntry>,
    names: &mut HashSet<String>,
    source: PathBuf,
    archive_path: String,
    metadata: Metadata,
) -> Result<()> {
    crate::validate_archive_path(&archive_path)?;
    if !names.insert(archive_path.clone()) {
        return Err(Error::InvalidInput(format!(
            "duplicate archive path: {archive_path}"
        )));
    }

    let file_type = metadata.file_type();
    let kind = if file_type.is_file() {
        EntryKind::File
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else if file_type.is_symlink() {
        EntryKind::Symlink
    } else {
        return Err(Error::InvalidInput(format!(
            "unsupported filesystem object: {}",
            source.display()
        )));
    };

    let mtime = FileTime::from_last_modification_time(&metadata);
    let link_target = if kind == EntryKind::Symlink {
        let target = fs::read_link(&source).at(&source)?;
        Some(
            target
                .to_str()
                .ok_or_else(|| {
                    Error::InvalidInput(format!(
                        "symlink target is not UTF-8: {}",
                        source.display()
                    ))
                })?
                .to_owned(),
        )
    } else {
        None
    };

    candidates.push(PlannedEntry {
        source,
        manifest: ManifestEntry {
            path: archive_path,
            kind,
            size: metadata.len(),
            mtime_secs: mtime.unix_seconds(),
            mtime_nanos: mtime.nanoseconds(),
            mode: metadata_mode(&metadata),
            attributes: metadata_attributes(&metadata),
            block_ordinal: None,
            blake3: [0; 32],
            sha256: [0; 32],
            link_target,
        },
    });
    Ok(())
}

fn path_to_archive(path: &Path) -> Result<String> {
    let mut output = String::new();
    for component in path.components() {
        let Component::Normal(value) = component else {
            return Err(Error::InvalidInput(format!(
                "non-normal input path component: {}",
                path.display()
            )));
        };
        let text = value.to_str().ok_or_else(|| {
            Error::InvalidInput(format!("input path is not UTF-8: {}", path.display()))
        })?;
        if !output.is_empty() {
            output.push('/');
        }
        output.push_str(text);
    }
    Ok(output)
}

pub(crate) fn hash_file(
    path: &Path,
    cancellation: &CancellationToken,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<([u8; 32], [u8; 32])> {
    let mut file = File::open(path).at(path)?;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    let mut buffer = vec![0; BUFFER_SIZE];
    loop {
        cancellation.check()?;
        let count = file.read(&mut buffer).at(path)?;
        if count == 0 {
            break;
        }
        blake3.update(&buffer[..count]);
        sha256.update(&buffer[..count]);
        on_bytes(count as u64);
    }
    Ok((*blake3.finalize().as_bytes(), sha256.finalize().into()))
}

#[cfg(unix)]
fn metadata_mode(metadata: &Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode()
}

#[cfg(not(unix))]
fn metadata_mode(_metadata: &Metadata) -> u32 {
    0
}

#[cfg(windows)]
fn metadata_attributes(metadata: &Metadata) -> u32 {
    use std::os::windows::fs::FileTypeExt;
    use std::os::windows::fs::MetadataExt;

    let mut attributes = metadata.file_attributes();
    if metadata.file_type().is_symlink_dir() {
        attributes |= maxpack_format::ATTRIBUTE_SYMLINK_DIRECTORY;
    }
    attributes
}

#[cfg(not(windows))]
fn metadata_attributes(_metadata: &Metadata) -> u32 {
    0
}
