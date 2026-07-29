use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use maxpack_format::{
    BlockRecord, Codec, Footer, FrameHeader, SUPERBLOCK_LEN, Superblock, encode_block_directory,
    encode_manifest, write_footer, write_frame_header, write_superblock,
};
use sha2::{Digest, Sha256};
use tempfile::Builder;

use crate::archive::Archive;
use crate::scan::{PlannedEntry, scan_inputs};
use crate::{CancellationToken, Error, IoResultExt, Phase, Progress, ProgressCallback, Result};

const BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct PackOptions {
    pub zstd_level: i32,
    pub verify: bool,
    pub threads: usize,
    pub memory_limit: u64,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            zstd_level: 22,
            verify: false,
            threads: 1,
            memory_limit: 8 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PackSummary {
    pub output: PathBuf,
    pub entries: u64,
    pub logical_bytes: u64,
    pub archive_bytes: u64,
    pub verified: bool,
    pub effective_zstd_level: i32,
}

pub(crate) fn pack(
    inputs: &[PathBuf],
    output: &Path,
    options: &PackOptions,
    cancellation: &CancellationToken,
    progress: &ProgressCallback,
) -> Result<PackSummary> {
    if output.exists() {
        return Err(Error::OutputExists(output.to_path_buf()));
    }
    if options.threads == 0 {
        return Err(Error::InvalidInput("threads must be at least 1".into()));
    }
    let zstd_level = effective_zstd_level(options.zstd_level, options.memory_limit)?;
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(Error::InvalidInput(format!(
            "output directory does not exist: {}",
            parent.display()
        )));
    }

    let plan = scan_inputs(inputs, cancellation, progress)?;
    let encoded_manifest = encode_manifest(&plan.manifest)?;
    let manifest_offset = SUPERBLOCK_LEN;
    let manifest_len = encoded_manifest.compressed.len() as u64;
    let index_offset = manifest_offset
        .checked_add(manifest_len)
        .ok_or_else(|| Error::Integrity("archive offset overflow".into()))?;
    let data_offset = index_offset;
    let superblock = Superblock {
        flags: 0,
        manifest_offset,
        manifest_len,
        manifest_raw_len: encoded_manifest.raw_len,
        index_offset,
        index_len: 0,
        data_offset,
        entry_count: plan.manifest.entries.len() as u64,
        logical_size: plan.logical_size,
    };
    let manifest_hash = *blake3::hash(&encoded_manifest.compressed).as_bytes();

    let mut temporary = Builder::new()
        .prefix(".maxpack-")
        .suffix(".mxp.tmp")
        .tempfile_in(parent)
        .at(parent)?;
    let temporary_path = temporary.path().to_path_buf();

    write_superblock(temporary.as_file_mut(), &superblock)?;
    temporary
        .as_file_mut()
        .write_all(&encoded_manifest.compressed)
        .at(&temporary_path)?;

    let mut records = Vec::new();
    let mut processed = 0_u64;
    for entry in &plan.entries {
        cancellation.check()?;
        if entry.manifest.kind != maxpack_format::EntryKind::File {
            continue;
        }
        let record = write_file_frame(
            temporary.as_file_mut(),
            entry,
            zstd_level,
            cancellation,
            &mut |bytes, stored| {
                processed = processed.saturating_add(bytes);
                progress(Progress {
                    phase: Phase::Pack,
                    processed,
                    total: plan.logical_size,
                    stored,
                });
            },
        )?;
        records.push(record);
    }

    let directory_offset = temporary
        .as_file_mut()
        .stream_position()
        .at(&temporary_path)?;
    let directory = encode_block_directory(&records)?;
    temporary
        .as_file_mut()
        .write_all(&directory)
        .at(&temporary_path)?;
    let directory_len = directory.len() as u64;
    let footer_offset = temporary
        .as_file_mut()
        .stream_position()
        .at(&temporary_path)?;
    temporary.as_file_mut().flush().at(&temporary_path)?;

    let (archive_blake3, archive_sha256) = hash_prefix(
        temporary.as_file_mut(),
        footer_offset,
        cancellation,
        &temporary_path,
    )?;
    write_footer(
        temporary.as_file_mut(),
        &Footer {
            block_directory_offset: directory_offset,
            block_directory_len: directory_len,
            block_count: records.len() as u64,
            archive_blake3,
            archive_sha256,
            manifest_hash,
        },
    )?;
    temporary.as_file_mut().sync_all().at(&temporary_path)?;

    if options.verify {
        let archive = Archive::open(&temporary_path)?;
        archive.test(cancellation, progress)?;
    }
    cancellation.check()?;

    let archive_bytes = temporary.as_file().metadata().at(&temporary_path)?.len();
    temporary
        .persist_noclobber(output)
        .map_err(|error| match error.error.kind() {
            std::io::ErrorKind::AlreadyExists => Error::OutputExists(output.to_path_buf()),
            _ => Error::Io {
                path: output.to_path_buf(),
                source: error.error,
            },
        })?;

    Ok(PackSummary {
        output: output.to_path_buf(),
        entries: plan.manifest.entries.len() as u64,
        logical_bytes: plan.logical_size,
        archive_bytes,
        verified: options.verify,
        effective_zstd_level: zstd_level,
    })
}

fn write_file_frame(
    output: &mut File,
    entry: &PlannedEntry,
    zstd_level: i32,
    cancellation: &CancellationToken,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<BlockRecord> {
    let ordinal = entry
        .manifest
        .block_ordinal
        .ok_or_else(|| Error::Integrity("planned file has no block ordinal".into()))?;
    let before = std::fs::metadata(&entry.source).at(&entry.source)?;
    if before.len() != entry.manifest.size {
        return Err(Error::InvalidInput(format!(
            "input changed during packing: {}",
            entry.source.display()
        )));
    }

    let frame_offset = output.stream_position().at(&entry.source)?;
    write_frame_header(
        &mut *output,
        &FrameHeader {
            codec: Codec::Zstd,
            ordinal,
            logical_len: entry.manifest.size,
            payload_len: 0,
            content_blake3: entry.manifest.blake3,
        },
    )?;
    let payload_offset = output.stream_position().at(&entry.source)?;

    let mut input = File::open(&entry.source).at(&entry.source)?;
    let mut encoder = zstd::stream::write::Encoder::new(&mut *output, zstd_level)
        .map_err(maxpack_format::FormatError::Io)?;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    let mut logical_len = 0_u64;
    let mut buffer = vec![0; BUFFER_SIZE];
    loop {
        cancellation.check()?;
        let count = input.read(&mut buffer).at(&entry.source)?;
        if count == 0 {
            break;
        }
        encoder.write_all(&buffer[..count]).at(&entry.source)?;
        blake3.update(&buffer[..count]);
        sha256.update(&buffer[..count]);
        logical_len = logical_len
            .checked_add(count as u64)
            .ok_or_else(|| Error::Integrity("file size overflow".into()))?;
        on_progress(count as u64, 0);
    }
    encoder.finish().map_err(maxpack_format::FormatError::Io)?;

    let end = output.stream_position().at(&entry.source)?;
    let mut payload_len = end
        .checked_sub(payload_offset)
        .ok_or_else(|| Error::Integrity("payload offset underflow".into()))?;
    let actual_blake3 = *blake3.finalize().as_bytes();
    let actual_sha256: [u8; 32] = sha256.finalize().into();
    if logical_len != entry.manifest.size
        || actual_blake3 != entry.manifest.blake3
        || actual_sha256 != entry.manifest.sha256
    {
        return Err(Error::InvalidInput(format!(
            "input changed during packing: {}",
            entry.source.display()
        )));
    }
    let mut codec = Codec::Zstd;
    let mut end = end;
    if payload_len >= logical_len {
        output.set_len(payload_offset).at(&entry.source)?;
        output
            .seek(SeekFrom::Start(payload_offset))
            .at(&entry.source)?;
        let (stored_len, stored_blake3, stored_sha256) =
            write_stored(output, &entry.source, cancellation)?;
        if stored_len != logical_len
            || stored_blake3 != actual_blake3
            || stored_sha256 != actual_sha256
        {
            return Err(Error::InvalidInput(format!(
                "input changed during store fallback: {}",
                entry.source.display()
            )));
        }
        codec = Codec::Store;
        payload_len = stored_len;
        end = output.stream_position().at(&entry.source)?;
    }

    let after = std::fs::metadata(&entry.source).at(&entry.source)?;
    if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
        return Err(Error::InvalidInput(format!(
            "input metadata changed during packing: {}",
            entry.source.display()
        )));
    }

    output
        .seek(SeekFrom::Start(frame_offset))
        .at(&entry.source)?;
    write_frame_header(
        &mut *output,
        &FrameHeader {
            codec,
            ordinal,
            logical_len,
            payload_len,
            content_blake3: actual_blake3,
        },
    )?;
    output.seek(SeekFrom::Start(end)).at(&entry.source)?;
    on_progress(0, end);

    Ok(BlockRecord {
        ordinal,
        frame_offset,
        payload_len,
        logical_len,
        codec,
        content_blake3: actual_blake3,
    })
}

fn write_stored(
    output: &mut File,
    source: &Path,
    cancellation: &CancellationToken,
) -> Result<(u64, [u8; 32], [u8; 32])> {
    let mut input = File::open(source).at(source)?;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut length = 0_u64;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    loop {
        cancellation.check()?;
        let count = input.read(&mut buffer).at(source)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count]).at(source)?;
        blake3.update(&buffer[..count]);
        sha256.update(&buffer[..count]);
        length = length
            .checked_add(count as u64)
            .ok_or_else(|| Error::Integrity("stored file size overflow".into()))?;
    }
    Ok((
        length,
        *blake3.finalize().as_bytes(),
        sha256.finalize().into(),
    ))
}

fn effective_zstd_level(requested: i32, memory_limit: u64) -> Result<i32> {
    const MIB: u64 = 1024 * 1024;
    if memory_limit < 32 * MIB {
        return Err(Error::InvalidInput(
            "phase-1 compression requires at least 32 MiB".into(),
        ));
    }
    let ceiling = if memory_limit < 128 * MIB {
        3
    } else if memory_limit < 512 * MIB {
        10
    } else if memory_limit < 2 * 1024 * MIB {
        19
    } else {
        22
    };
    Ok(requested.clamp(-7, ceiling))
}

fn hash_prefix(
    file: &mut File,
    length: u64,
    cancellation: &CancellationToken,
    path: &Path,
) -> Result<([u8; 32], [u8; 32])> {
    file.seek(SeekFrom::Start(0)).at(path)?;
    let mut remaining = length;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    while remaining > 0 {
        cancellation.check()?;
        let wanted = usize::try_from(remaining.min(BUFFER_SIZE as u64))
            .map_err(|_| Error::Integrity("hash buffer length overflow".into()))?;
        let count = file.read(&mut buffer[..wanted]).at(path)?;
        if count == 0 {
            return Err(Error::Integrity(
                "temporary archive ended before footer".into(),
            ));
        }
        blake3.update(&buffer[..count]);
        sha256.update(&buffer[..count]);
        remaining -= count as u64;
    }
    file.seek(SeekFrom::Start(length)).at(path)?;
    Ok((*blake3.finalize().as_bytes(), sha256.finalize().into()))
}
