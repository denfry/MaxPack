use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::path::PathBuf;

use maxpack_core::{Archive, CancellationToken, PackOptions, UnpackOptions};
use proptest::prelude::*;
use tempfile::tempdir;

fn silent(_: maxpack_core::Progress) {}

#[test]
fn round_trip_directory_with_unicode_and_empty_entries() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::create_dir(source.join("empty")).unwrap();
    fs::create_dir(source.join("данные")).unwrap();
    fs::write(source.join("zero.bin"), []).unwrap();
    fs::write(source.join("данные").join("😀.txt"), "Привет, MaxPack!\n").unwrap();
    fs::write(source.join("repeated.bin"), vec![b'A'; 512 * 1024]).unwrap();

    let archive_path = temp.path().join("sample.mxp");
    let token = CancellationToken::default();
    let summary = maxpack_core::pack(
        std::slice::from_ref(&source),
        &archive_path,
        &PackOptions {
            zstd_level: 3,
            verify: true,
            ..PackOptions::default()
        },
        &token,
        &silent,
    )
    .unwrap();
    assert!(summary.verified);

    let archive = Archive::open(&archive_path).unwrap();
    assert_eq!(archive.info().entries.len(), 6);
    assert!(archive.info().store_blocks >= 1);
    archive.test(&token, &silent).unwrap();

    let destination = temp.path().join("out");
    archive
        .unpack(&destination, &UnpackOptions, &token, &silent)
        .unwrap();
    let restored = destination.join("source");
    assert!(restored.join("empty").is_dir());
    assert_eq!(fs::read(restored.join("zero.bin")).unwrap(), b"");
    assert_eq!(
        fs::read_to_string(restored.join("данные").join("😀.txt")).unwrap(),
        "Привет, MaxPack!\n"
    );
    assert_eq!(
        fs::read(restored.join("repeated.bin")).unwrap(),
        vec![b'A'; 512 * 1024]
    );
}

#[test]
fn mutations_of_valid_archive_never_panic() {
    let temp = tempdir().unwrap();
    let input = temp.path().join("input.bin");
    fs::write(
        &input,
        (0_u32..65_536).map(|value| value as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    let archive_path = temp.path().join("valid.mxp");
    let token = CancellationToken::default();
    maxpack_core::pack(
        &[input],
        &archive_path,
        &PackOptions {
            zstd_level: 1,
            verify: true,
            ..PackOptions::default()
        },
        &token,
        &silent,
    )
    .unwrap();
    let original = fs::read(&archive_path).unwrap();
    let corrupted_path = temp.path().join("mutated.mxp");

    for mutation in 0..256_usize {
        let mut bytes = original.clone();
        let index = mutation.wrapping_mul(104_729) % bytes.len();
        bytes[index] ^= 1 << (mutation % 8);
        fs::write(&corrupted_path, bytes).unwrap();
        let outcome = std::panic::catch_unwind(|| {
            if let Ok(archive) = Archive::open(&corrupted_path) {
                let _ = archive.test(&token, &silent);
            }
        });
        assert!(outcome.is_ok(), "mutation {mutation} caused a panic");
    }
}

#[test]
fn corrupted_payload_is_rejected() {
    let temp = tempdir().unwrap();
    let input = temp.path().join("input.bin");
    fs::write(&input, vec![42_u8; 64 * 1024]).unwrap();
    let archive_path = temp.path().join("corrupt.mxp");
    let token = CancellationToken::default();
    maxpack_core::pack(
        &[input],
        &archive_path,
        &PackOptions {
            zstd_level: 1,
            verify: false,
            ..PackOptions::default()
        },
        &token,
        &silent,
    )
    .unwrap();

    let archive = Archive::open(&archive_path).unwrap();
    let info = archive.info();
    assert_eq!(info.entries.len(), 1);
    drop(archive);

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&archive_path)
        .unwrap();
    let length = file.metadata().unwrap().len();
    file.seek(SeekFrom::Start(length / 2)).unwrap();
    let mut byte = [0; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Current(-1)).unwrap();
    byte[0] ^= 0x80;
    file.write_all(&byte).unwrap();
    drop(file);

    if let Ok(archive) = Archive::open(&archive_path) {
        assert!(archive.test(&token, &silent).is_err());
    }
}

#[test]
fn incomplete_tail_after_commit_is_ignored() {
    let temp = tempdir().unwrap();
    let input = temp.path().join("input.txt");
    fs::write(&input, b"committed data").unwrap();
    let archive_path = temp.path().join("tail.mxp");
    let token = CancellationToken::default();
    maxpack_core::pack(
        &[input],
        &archive_path,
        &PackOptions {
            zstd_level: 1,
            verify: true,
            ..PackOptions::default()
        },
        &token,
        &silent,
    )
    .unwrap();
    let committed_len = fs::metadata(&archive_path).unwrap().len();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&archive_path)
        .unwrap();
    file.write_all(b"MXPF incomplete interrupted tail").unwrap();
    drop(file);

    let archive = Archive::open(&archive_path).unwrap();
    assert_eq!(archive.info().archive_bytes, committed_len);
    archive.test(&token, &silent).unwrap();
}

#[test]
fn cancellation_never_commits_output() {
    let temp = tempdir().unwrap();
    let input = temp.path().join("input");
    fs::write(&input, b"data").unwrap();
    let output = temp.path().join("cancelled.mxp");
    let token = CancellationToken::default();
    token.cancel();
    assert!(
        maxpack_core::pack(&[input], &output, &PackOptions::default(), &token, &silent,).is_err()
    );
    assert!(!output.exists());
}

#[test]
fn existing_output_is_not_overwritten() {
    let temp = tempdir().unwrap();
    let input = temp.path().join("input");
    fs::write(&input, b"data").unwrap();
    let output = temp.path().join("existing.mxp");
    fs::write(&output, b"keep me").unwrap();
    let token = CancellationToken::default();
    assert!(
        maxpack_core::pack(&[input], &output, &PackOptions::default(), &token, &silent,).is_err()
    );
    assert_eq!(fs::read(&output).unwrap(), b"keep me");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn arbitrary_bytes_round_trip(
        bytes in proptest::collection::vec(any::<u8>(), 0..256 * 1024),
        prefix in "[a-zA-Z0-9 _-]{1,32}",
    ) {
        let temp = tempdir().unwrap();
        let source = temp.path().join("input");
        fs::create_dir(&source).unwrap();
        let file_name = format!("{prefix}-😀.bin");
        fs::write(source.join(&file_name), &bytes).unwrap();
        let archive_path = temp.path().join("property.mxp");
        let token = CancellationToken::default();

        maxpack_core::pack(
            std::slice::from_ref(&source),
            &archive_path,
            &PackOptions {
                zstd_level: 1,
                verify: true,
                ..PackOptions::default()
            },
            &token,
            &silent,
        ).unwrap();
        let archive = Archive::open(&archive_path).unwrap();
        let destination = temp.path().join("restored");
        archive.unpack(&destination, &UnpackOptions, &token, &silent).unwrap();

        prop_assert_eq!(
            fs::read(destination.join("input").join(file_name)).unwrap(),
            bytes
        );
    }

    #[test]
    fn arbitrary_archive_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..128 * 1024)) {
        let temp = tempdir().unwrap();
        let archive_path = temp.path().join("arbitrary.mxp");
        fs::write(&archive_path, bytes).unwrap();
        let outcome = std::panic::catch_unwind(|| {
            let _ = Archive::open(&archive_path);
        });
        prop_assert!(outcome.is_ok());
    }
}

#[cfg(unix)]
#[test]
fn dangling_relative_symlink_round_trips_without_following() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("links");
    fs::create_dir(&source).unwrap();
    std::os::unix::fs::symlink("missing-target", source.join("dangling")).unwrap();
    let archive_path = temp.path().join("links.mxp");
    let token = CancellationToken::default();
    maxpack_core::pack(
        &[source],
        &archive_path,
        &PackOptions {
            zstd_level: 1,
            verify: true,
            ..PackOptions::default()
        },
        &token,
        &silent,
    )
    .unwrap();
    let archive = Archive::open(&archive_path).unwrap();
    let destination = temp.path().join("out");
    archive
        .unpack(&destination, &UnpackOptions, &token, &silent)
        .unwrap();
    assert_eq!(
        fs::read_link(destination.join("links").join("dangling")).unwrap(),
        PathBuf::from("missing-target")
    );
}
