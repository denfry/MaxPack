use std::io::{self, Read, Write};

use thiserror::Error;

pub const SUPERBLOCK_MAGIC: [u8; 8] = *b"MXPACK1\0";
pub const FRAME_MAGIC: [u8; 4] = *b"MXPF";
pub const DIRECTORY_MAGIC: [u8; 8] = *b"MXPDIR1\0";
pub const FOOTER_MAGIC: [u8; 8] = *b"MXPCOM1\0";
pub const FORMAT_MAJOR: u16 = 1;
pub const FORMAT_MINOR: u16 = 0;
pub const SUPERBLOCK_LEN: u64 = 112;
pub const FRAME_HEADER_LEN: u64 = 96;
pub const FOOTER_LEN: u64 = 168;
pub const MAX_MANIFEST_RAW: u64 = 512 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 1024 * 1024;
pub const MAX_ENTRIES: u64 = 10_000_000;
pub const ATTRIBUTE_SYMLINK_DIRECTORY: u32 = 1 << 31;

#[derive(Debug, Error)]
pub enum FormatError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid archive: {0}")]
    Invalid(&'static str),
    #[error("invalid archive: {0}")]
    InvalidOwned(String),
    #[error("unsupported format version {major}.{minor}")]
    UnsupportedVersion { major: u16, minor: u16 },
    #[error("unsupported codec id {0}")]
    UnsupportedCodec(u8),
    #[error("numeric value does not fit this platform")]
    SizeOverflow,
}

pub type Result<T> = std::result::Result<T, FormatError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Codec {
    Store = 0,
    Zstd = 1,
}

impl TryFrom<u8> for Codec {
    type Error = FormatError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Store),
            1 => Ok(Self::Zstd),
            other => Err(FormatError::UnsupportedCodec(other)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum EntryKind {
    File = 0,
    Directory = 1,
    Symlink = 2,
}

impl TryFrom<u8> for EntryKind {
    type Error = FormatError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::File),
            1 => Ok(Self::Directory),
            2 => Ok(Self::Symlink),
            _ => Err(FormatError::Invalid("unknown manifest entry kind")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub mode: u32,
    pub attributes: u32,
    pub block_ordinal: Option<u64>,
    pub blake3: [u8; 32],
    pub sha256: [u8; 32],
    pub link_target: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub entries: Vec<ManifestEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedManifest {
    pub compressed: Vec<u8>,
    pub raw_len: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Superblock {
    pub flags: u32,
    pub manifest_offset: u64,
    pub manifest_len: u64,
    pub manifest_raw_len: u64,
    pub index_offset: u64,
    pub index_len: u64,
    pub data_offset: u64,
    pub entry_count: u64,
    pub logical_size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub codec: Codec,
    pub ordinal: u64,
    pub logical_len: u64,
    pub payload_len: u64,
    pub content_blake3: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockRecord {
    pub ordinal: u64,
    pub frame_offset: u64,
    pub payload_len: u64,
    pub logical_len: u64,
    pub codec: Codec,
    pub content_blake3: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Footer {
    pub block_directory_offset: u64,
    pub block_directory_len: u64,
    pub block_count: u64,
    pub archive_blake3: [u8; 32],
    pub archive_sha256: [u8; 32],
    pub manifest_hash: [u8; 32],
}

pub fn encode_manifest(manifest: &Manifest) -> Result<EncodedManifest> {
    if manifest.entries.len() as u64 > MAX_ENTRIES {
        return Err(FormatError::Invalid("too many manifest entries"));
    }

    let mut raw = Vec::new();
    put_u64(&mut raw, manifest.entries.len() as u64)?;
    for entry in &manifest.entries {
        put_string(&mut raw, &entry.path)?;
        raw.push(entry.kind as u8);
        put_u64(&mut raw, entry.size)?;
        raw.extend_from_slice(&entry.mtime_secs.to_le_bytes());
        raw.extend_from_slice(&entry.mtime_nanos.to_le_bytes());
        raw.extend_from_slice(&entry.mode.to_le_bytes());
        raw.extend_from_slice(&entry.attributes.to_le_bytes());
        put_u64(&mut raw, entry.block_ordinal.unwrap_or(u64::MAX))?;
        raw.extend_from_slice(&entry.blake3);
        raw.extend_from_slice(&entry.sha256);
        match &entry.link_target {
            Some(target) => {
                raw.push(1);
                put_string(&mut raw, target)?;
            }
            None => raw.push(0),
        }
    }

    if raw.len() as u64 > MAX_MANIFEST_RAW {
        return Err(FormatError::Invalid("manifest exceeds format safety limit"));
    }
    let raw_len = raw.len() as u64;
    let compressed = zstd::stream::encode_all(raw.as_slice(), 19)?;
    Ok(EncodedManifest {
        compressed,
        raw_len,
    })
}

pub fn decode_manifest(compressed: &[u8], expected_raw_len: u64) -> Result<Manifest> {
    if expected_raw_len > MAX_MANIFEST_RAW {
        return Err(FormatError::Invalid(
            "manifest raw size exceeds safety limit",
        ));
    }

    let mut decoder = zstd::stream::read::Decoder::new(compressed)?;
    let mut raw = Vec::with_capacity(
        usize::try_from(expected_raw_len.min(16 * 1024 * 1024))
            .map_err(|_| FormatError::SizeOverflow)?,
    );
    decoder
        .by_ref()
        .take(expected_raw_len.saturating_add(1))
        .read_to_end(&mut raw)?;
    if raw.len() as u64 != expected_raw_len {
        return Err(FormatError::Invalid(
            "manifest decompressed length mismatch",
        ));
    }

    let mut cursor = io::Cursor::new(raw);
    let count = get_u64(&mut cursor)?;
    if count > MAX_ENTRIES {
        return Err(FormatError::Invalid("manifest entry count exceeds limit"));
    }
    let capacity = usize::try_from(count.min(1_000_000)).map_err(|_| FormatError::SizeOverflow)?;
    let mut entries = Vec::with_capacity(capacity);
    for _ in 0..count {
        let path = get_string(&mut cursor)?;
        let kind = EntryKind::try_from(get_u8(&mut cursor)?)?;
        let size = get_u64(&mut cursor)?;
        let mtime_secs = get_i64(&mut cursor)?;
        let mtime_nanos = get_u32(&mut cursor)?;
        if mtime_nanos >= 1_000_000_000 {
            return Err(FormatError::Invalid("invalid mtime nanoseconds"));
        }
        let mode = get_u32(&mut cursor)?;
        let attributes = get_u32(&mut cursor)?;
        let ordinal = get_u64(&mut cursor)?;
        let mut blake3 = [0; 32];
        cursor.read_exact(&mut blake3)?;
        let mut sha256 = [0; 32];
        cursor.read_exact(&mut sha256)?;
        let link_target = match get_u8(&mut cursor)? {
            0 => None,
            1 => Some(get_string(&mut cursor)?),
            _ => return Err(FormatError::Invalid("invalid link-target marker")),
        };

        let block_ordinal = (ordinal != u64::MAX).then_some(ordinal);
        match kind {
            EntryKind::File if block_ordinal.is_none() => {
                return Err(FormatError::Invalid("file has no data block"));
            }
            EntryKind::Directory if block_ordinal.is_some() || link_target.is_some() => {
                return Err(FormatError::Invalid("directory has data or link target"));
            }
            EntryKind::Symlink if block_ordinal.is_some() || link_target.is_none() => {
                return Err(FormatError::Invalid("invalid symlink recipe"));
            }
            _ => {}
        }

        entries.push(ManifestEntry {
            path,
            kind,
            size,
            mtime_secs,
            mtime_nanos,
            mode,
            attributes,
            block_ordinal,
            blake3,
            sha256,
            link_target,
        });
    }
    if cursor.position() != cursor.get_ref().len() as u64 {
        return Err(FormatError::Invalid("trailing bytes in manifest"));
    }
    Ok(Manifest { entries })
}

pub fn write_superblock<W: Write>(mut writer: W, value: &Superblock) -> Result<()> {
    let mut bytes = Vec::with_capacity(SUPERBLOCK_LEN as usize);
    bytes.extend_from_slice(&SUPERBLOCK_MAGIC);
    bytes.extend_from_slice(&FORMAT_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&FORMAT_MINOR.to_le_bytes());
    bytes.extend_from_slice(&value.flags.to_le_bytes());
    bytes.extend_from_slice(&value.manifest_offset.to_le_bytes());
    bytes.extend_from_slice(&value.manifest_len.to_le_bytes());
    bytes.extend_from_slice(&value.manifest_raw_len.to_le_bytes());
    bytes.extend_from_slice(&value.index_offset.to_le_bytes());
    bytes.extend_from_slice(&value.index_len.to_le_bytes());
    bytes.extend_from_slice(&value.data_offset.to_le_bytes());
    bytes.extend_from_slice(&value.entry_count.to_le_bytes());
    bytes.extend_from_slice(&value.logical_size.to_le_bytes());
    let checksum = blake3::hash(&bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    debug_assert_eq!(bytes.len() as u64, SUPERBLOCK_LEN);
    writer.write_all(&bytes)?;
    Ok(())
}

pub fn read_superblock<R: Read>(mut reader: R) -> Result<Superblock> {
    let mut bytes = [0; SUPERBLOCK_LEN as usize];
    reader.read_exact(&mut bytes)?;
    if bytes[..8] != SUPERBLOCK_MAGIC {
        return Err(FormatError::Invalid("bad superblock magic"));
    }
    let expected = blake3::hash(&bytes[..80]);
    if bytes[80..112] != *expected.as_bytes() {
        return Err(FormatError::Invalid("superblock checksum mismatch"));
    }
    let mut cursor = io::Cursor::new(&bytes[8..80]);
    let major = get_u16(&mut cursor)?;
    let minor = get_u16(&mut cursor)?;
    if major != FORMAT_MAJOR {
        return Err(FormatError::UnsupportedVersion { major, minor });
    }
    let flags = get_u32(&mut cursor)?;
    let manifest_offset = get_u64(&mut cursor)?;
    let manifest_len = get_u64(&mut cursor)?;
    let manifest_raw_len = get_u64(&mut cursor)?;
    let index_offset = get_u64(&mut cursor)?;
    let index_len = get_u64(&mut cursor)?;
    let data_offset = get_u64(&mut cursor)?;
    let entry_count = get_u64(&mut cursor)?;
    let logical_size = get_u64(&mut cursor)?;
    Ok(Superblock {
        flags,
        manifest_offset,
        manifest_len,
        manifest_raw_len,
        index_offset,
        index_len,
        data_offset,
        entry_count,
        logical_size,
    })
}

pub fn write_frame_header<W: Write>(mut writer: W, value: &FrameHeader) -> Result<()> {
    let mut bytes = Vec::with_capacity(FRAME_HEADER_LEN as usize);
    bytes.extend_from_slice(&FRAME_MAGIC);
    bytes.push(1);
    bytes.push(value.codec as u8);
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes.extend_from_slice(&value.ordinal.to_le_bytes());
    bytes.extend_from_slice(&value.logical_len.to_le_bytes());
    bytes.extend_from_slice(&value.payload_len.to_le_bytes());
    bytes.extend_from_slice(&value.content_blake3);
    let checksum = blake3::hash(&bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    debug_assert_eq!(bytes.len() as u64, FRAME_HEADER_LEN);
    writer.write_all(&bytes)?;
    Ok(())
}

pub fn read_frame_header<R: Read>(mut reader: R) -> Result<FrameHeader> {
    let mut bytes = [0; FRAME_HEADER_LEN as usize];
    reader.read_exact(&mut bytes)?;
    if bytes[..4] != FRAME_MAGIC {
        return Err(FormatError::Invalid("bad data-frame magic"));
    }
    if bytes[4] != 1 {
        return Err(FormatError::Invalid("unsupported data-frame type"));
    }
    let expected = blake3::hash(&bytes[..64]);
    if bytes[64..96] != *expected.as_bytes() {
        return Err(FormatError::Invalid("data-frame header checksum mismatch"));
    }
    let codec = Codec::try_from(bytes[5])?;
    let mut cursor = io::Cursor::new(&bytes[8..64]);
    let ordinal = get_u64(&mut cursor)?;
    let logical_len = get_u64(&mut cursor)?;
    let payload_len = get_u64(&mut cursor)?;
    let mut content_blake3 = [0; 32];
    cursor.read_exact(&mut content_blake3)?;
    Ok(FrameHeader {
        codec,
        ordinal,
        logical_len,
        payload_len,
        content_blake3,
    })
}

pub fn encode_block_directory(records: &[BlockRecord]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&DIRECTORY_MAGIC);
    put_u64(&mut bytes, records.len() as u64)?;
    for record in records {
        put_u64(&mut bytes, record.ordinal)?;
        put_u64(&mut bytes, record.frame_offset)?;
        put_u64(&mut bytes, record.payload_len)?;
        put_u64(&mut bytes, record.logical_len)?;
        bytes.push(record.codec as u8);
        bytes.extend_from_slice(&[0; 7]);
        bytes.extend_from_slice(&record.content_blake3);
    }
    let checksum = blake3::hash(&bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    Ok(bytes)
}

pub fn decode_block_directory(bytes: &[u8], max_blocks: u64) -> Result<Vec<BlockRecord>> {
    if bytes.len() < 48 || bytes[..8] != DIRECTORY_MAGIC {
        return Err(FormatError::Invalid("bad block-directory magic"));
    }
    let payload_len = bytes.len() - 32;
    let expected = blake3::hash(&bytes[..payload_len]);
    if bytes[payload_len..] != *expected.as_bytes() {
        return Err(FormatError::Invalid("block-directory checksum mismatch"));
    }
    let mut cursor = io::Cursor::new(&bytes[8..payload_len]);
    let count = get_u64(&mut cursor)?;
    if count > max_blocks || count > MAX_ENTRIES {
        return Err(FormatError::Invalid("block count exceeds limit"));
    }
    let mut records = Vec::with_capacity(
        usize::try_from(count.min(1_000_000)).map_err(|_| FormatError::SizeOverflow)?,
    );
    for _ in 0..count {
        let ordinal = get_u64(&mut cursor)?;
        let frame_offset = get_u64(&mut cursor)?;
        let payload_len = get_u64(&mut cursor)?;
        let logical_len = get_u64(&mut cursor)?;
        let codec = Codec::try_from(get_u8(&mut cursor)?)?;
        let mut reserved = [0; 7];
        cursor.read_exact(&mut reserved)?;
        if reserved != [0; 7] {
            return Err(FormatError::Invalid(
                "non-zero block-directory reserved bytes",
            ));
        }
        let mut content_blake3 = [0; 32];
        cursor.read_exact(&mut content_blake3)?;
        records.push(BlockRecord {
            ordinal,
            frame_offset,
            payload_len,
            logical_len,
            codec,
            content_blake3,
        });
    }
    if cursor.position() != (payload_len - 8) as u64 {
        return Err(FormatError::Invalid("trailing bytes in block directory"));
    }
    Ok(records)
}

pub fn write_footer<W: Write>(mut writer: W, value: &Footer) -> Result<()> {
    let mut bytes = Vec::with_capacity(FOOTER_LEN as usize);
    bytes.extend_from_slice(&FOOTER_MAGIC);
    bytes.extend_from_slice(&FORMAT_MAJOR.to_le_bytes());
    bytes.extend_from_slice(&FORMAT_MINOR.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&value.block_directory_offset.to_le_bytes());
    bytes.extend_from_slice(&value.block_directory_len.to_le_bytes());
    bytes.extend_from_slice(&value.block_count.to_le_bytes());
    bytes.extend_from_slice(&value.archive_blake3);
    bytes.extend_from_slice(&value.archive_sha256);
    bytes.extend_from_slice(&value.manifest_hash);
    let checksum = blake3::hash(&bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    debug_assert_eq!(bytes.len() as u64, FOOTER_LEN);
    writer.write_all(&bytes)?;
    Ok(())
}

pub fn read_footer<R: Read>(mut reader: R) -> Result<Footer> {
    let mut bytes = [0; FOOTER_LEN as usize];
    reader.read_exact(&mut bytes)?;
    if bytes[..8] != FOOTER_MAGIC {
        return Err(FormatError::Invalid("bad commit-footer magic"));
    }
    let expected = blake3::hash(&bytes[..136]);
    if bytes[136..168] != *expected.as_bytes() {
        return Err(FormatError::Invalid("commit-footer checksum mismatch"));
    }
    let mut cursor = io::Cursor::new(&bytes[8..136]);
    let major = get_u16(&mut cursor)?;
    let minor = get_u16(&mut cursor)?;
    if major != FORMAT_MAJOR {
        return Err(FormatError::UnsupportedVersion { major, minor });
    }
    let flags = get_u32(&mut cursor)?;
    if flags != 0 {
        return Err(FormatError::Invalid("unsupported footer flags"));
    }
    let block_directory_offset = get_u64(&mut cursor)?;
    let block_directory_len = get_u64(&mut cursor)?;
    let block_count = get_u64(&mut cursor)?;
    let mut archive_blake3 = [0; 32];
    cursor.read_exact(&mut archive_blake3)?;
    let mut archive_sha256 = [0; 32];
    cursor.read_exact(&mut archive_sha256)?;
    let mut manifest_hash = [0; 32];
    cursor.read_exact(&mut manifest_hash)?;
    Ok(Footer {
        block_directory_offset,
        block_directory_len,
        block_count,
        archive_blake3,
        archive_sha256,
        manifest_hash,
    })
}

fn put_u64(output: &mut Vec<u8>, value: u64) -> Result<()> {
    output.write_all(&value.to_le_bytes())?;
    Ok(())
}

fn get_u8<R: Read>(reader: &mut R) -> Result<u8> {
    let mut bytes = [0; 1];
    reader.read_exact(&mut bytes)?;
    Ok(bytes[0])
}

fn get_u16<R: Read>(reader: &mut R) -> Result<u16> {
    let mut bytes = [0; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_le_bytes(bytes))
}

fn get_u32<R: Read>(reader: &mut R) -> Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn get_u64<R: Read>(reader: &mut R) -> Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn get_i64<R: Read>(reader: &mut R) -> Result<i64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(i64::from_le_bytes(bytes))
}

fn put_string(output: &mut Vec<u8>, value: &str) -> Result<()> {
    if value.len() > MAX_PATH_BYTES {
        return Err(FormatError::Invalid("manifest string exceeds safety limit"));
    }
    put_u64(output, value.len() as u64)?;
    output.write_all(value.as_bytes())?;
    Ok(())
}

fn get_string<R: Read>(reader: &mut R) -> Result<String> {
    let length = get_u64(reader)?;
    if length > MAX_PATH_BYTES as u64 {
        return Err(FormatError::Invalid("manifest string exceeds safety limit"));
    }
    let mut bytes = vec![0; usize::try_from(length).map_err(|_| FormatError::SizeOverflow)?];
    reader.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| FormatError::Invalid("manifest string is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trip() {
        let manifest = Manifest {
            entries: vec![ManifestEntry {
                path: "данные/hello.txt".into(),
                kind: EntryKind::File,
                size: 5,
                mtime_secs: 123,
                mtime_nanos: 456,
                mode: 0o644,
                attributes: 0,
                block_ordinal: Some(0),
                blake3: [1; 32],
                sha256: [2; 32],
                link_target: None,
            }],
        };
        let encoded = encode_manifest(&manifest).unwrap();
        assert_eq!(
            decode_manifest(&encoded.compressed, encoded.raw_len).unwrap(),
            manifest
        );
    }

    #[test]
    fn frame_header_round_trip() {
        let header = FrameHeader {
            codec: Codec::Zstd,
            ordinal: 17,
            logical_len: u32::MAX as u64 + 10,
            payload_len: 99,
            content_blake3: [9; 32],
        };
        let mut bytes = Vec::new();
        write_frame_header(&mut bytes, &header).unwrap();
        assert_eq!(read_frame_header(bytes.as_slice()).unwrap(), header);
    }

    #[test]
    fn footer_round_trip() {
        let footer = Footer {
            block_directory_offset: 10,
            block_directory_len: 20,
            block_count: 30,
            archive_blake3: [3; 32],
            archive_sha256: [4; 32],
            manifest_hash: [5; 32],
        };
        let mut bytes = Vec::new();
        write_footer(&mut bytes, &footer).unwrap();
        assert_eq!(read_footer(bytes.as_slice()).unwrap(), footer);
    }
}
