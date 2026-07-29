#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use maxpack_format::{
    FOOTER_LEN, SUPERBLOCK_LEN, decode_block_directory, decode_manifest, read_footer,
    read_superblock,
};

fuzz_target!(|data: &[u8]| {
    if data.len() >= SUPERBLOCK_LEN as usize {
        let _ = read_superblock(Cursor::new(&data[..SUPERBLOCK_LEN as usize]));
    }
    if data.len() >= FOOTER_LEN as usize {
        let start = data.len() - FOOTER_LEN as usize;
        let _ = read_footer(Cursor::new(&data[start..]));
    }
    let _ = decode_block_directory(data, 100_000);
    let expected_manifest_size = data.first().copied().unwrap_or(0) as u64 * 4096;
    let _ = decode_manifest(data, expected_manifest_size);
});
