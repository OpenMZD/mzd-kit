// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for streaming POSIX USTAR tar archiving/extraction (`Strict` `p1` RelFS policy),
//! path/symlink validation, and pipelined SHA-256 hashing.

#![forbid(unsafe_code)]

use super::header::build_ustar_header;
use super::pipeline::PipelinedSha256;
use super::tree::{validate_extract_relpath, validate_symlink_for_policy};
use super::*;
use crate::OptionA2Error;
use crate::sha256::Sha256;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

#[test]
fn tar_round_trip_long_paths_symlinks_and_tree_sha256_exact() {
    let base = std::env::temp_dir().join(format!("mzd-tar-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("p1_src");
    let dst = base.join("p1_dst");
    let tar = base.join("MZD_RECOVERY/p1-backup.tar");

    // Build realistic nested resources tree incl. >100-byte GNU LongName path & relative symlink
    let deep = src.join(
        "jci/opera/opera_dir/userjs/resources/fonts/extra_long_regional_voice_tts_pack_eu_na_4a",
    );
    fs::create_dir_all(&deep).unwrap();
    let long_file = deep.join("voice_database_manifest_and_acoustic_model_segment_001.bin");
    let payload = vec![0x5Au8; 131_077]; // non-512-aligned > 2x IO_CHUNK
    fs::write(&long_file, &payload).unwrap();
    fs::set_permissions(&long_file, fs::Permissions::from_mode(0o644)).unwrap();

    let small = src.join("version.txt");
    fs::write(&small, b"74.00.324A\n").unwrap();
    symlink("version.txt", src.join("current_version.txt")).unwrap();

    let mut progress_ticks = 0usize;
    let rep = archive_dir_to_tar(&src, &tar, |done, total| {
        assert!(done <= total);
        progress_ticks += 1;
    })
    .unwrap();
    assert!(progress_ticks >= 3);
    assert_eq!(rep.file_count, 2);
    assert_eq!(rep.total_bytes, payload.len() as u64 + 11);

    verify_tar_file_sha256(&tar, rep.tar_sha256, |_, _| {}).unwrap();
    let ext = extract_tar_to_dir(&tar, &dst, Some(rep.tar_sha256), |_, _| {}).unwrap();
    assert_eq!(ext.extracted_files, 2);
    assert_eq!(ext.extracted_bytes, rep.total_bytes);

    let verify = hash_dir_tree(&dst, |_, _| {}).unwrap();
    assert_eq!(verify.tree_sha256, rep.tree_sha256);
    assert_eq!(verify.file_count, rep.file_count);
    assert_eq!(verify.total_bytes, rep.total_bytes);

    // Top-level Reliance/ext4 `lost+found` on either source or target is ignored cleanly (P2-2)
    fs::create_dir_all(dst.join("lost+found")).unwrap();
    fs::write(dst.join("lost+found/#001"), b"fsck-orphan").unwrap();
    let verify_with_lf = hash_dir_tree(&dst, |_, _| {}).unwrap();
    assert_eq!(verify_with_lf.tree_sha256, rep.tree_sha256);

    // Tamper 1 byte -> hash_dir_tree MUST detect!
    fs::write(dst.join("version.txt"), b"74.00.324B\n").unwrap();
    let tampered = hash_dir_tree(&dst, |_, _| {}).unwrap();
    assert_ne!(tampered.tree_sha256, rep.tree_sha256);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn extract_rejects_path_traversal_and_escaping_symlink() {
    assert!(validate_extract_relpath("../etc/passwd").is_err());
    assert!(validate_extract_relpath("/etc/passwd").is_err());
    assert!(validate_extract_relpath("a/../../b").is_err());
    assert!(
        validate_symlink_for_policy(Path::new("a/link"), "../../escape", TarTreePolicy::Strict)
            .is_err()
    );
    assert!(
        validate_symlink_for_policy(Path::new("a/link"), "/etc/shadow", TarTreePolicy::Strict)
            .is_err()
    );
    assert!(
        validate_symlink_for_policy(Path::new("a/link"), "../ok", TarTreePolicy::Strict).is_ok()
    );
    assert!(
        validate_symlink_for_policy(
            Path::new("lib/ld-linux-armhf.so.3"),
            "/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3",
            TarTreePolicy::OsRootfs
        )
        .is_ok()
    );
    assert!(
        validate_symlink_for_policy(
            Path::new("a/link"),
            "/../../escape",
            TarTreePolicy::OsRootfs
        )
        .is_err()
    );
}

#[test]
fn strict_tar_rejects_abs_symlinks_pax_hardlinks_and_dev_nodes() {
    let base = std::env::temp_dir().join(format!("mzd-tar-strict-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("src");
    fs::create_dir_all(src.join("lib")).unwrap();
    symlink(
        "/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3",
        src.join("lib/ld-linux-armhf.so.3"),
    )
    .unwrap();
    assert!(archive_dir_to_tar(&src, &base.join("out.tar"), |_, _| {}).is_err());

    for (label, tf, link) in [
        ("pax", b'x', ""),
        ("hardlink", b'1', "bin/busybox"),
        ("chardev", b'3', ""),
    ] {
        let tar_path = base.join(format!("{label}.tar"));
        let mut raw = Vec::new();
        raw.extend_from_slice(&build_ustar_header("item", 0o644, 0, 0, tf, link).unwrap());
        raw.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
        fs::write(&tar_path, &raw).unwrap();
        assert!(
            extract_tar_to_dir(&tar_path, &base.join(label), None, |_, _| {}).is_err(),
            "Strict tar extract must reject {label}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn extract_rejects_u32_wrapping_metadata_sizes_fail_closed() {
    let base = std::env::temp_dir().join(format!("mzd-tar-u32-wrap-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let wrapped_len = (1u64 << 32) + 32;
    let tar_path = base.join("gnu_longname.tar");
    let dst = base.join("dst-gnu");
    let mut raw = Vec::new();
    let hdr = build_ustar_header("././@LongLink", 0o644, wrapped_len, 0, b'L', "").unwrap();
    raw.extend_from_slice(&hdr);
    raw.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
    fs::write(&tar_path, &raw).unwrap();

    let err = extract_tar_to_dir(&tar_path, &dst, None, |_, _| {})
        .expect_err("must reject 32-bit-wrapping metadata size");
    assert!(
        matches!(err, OptionA2Error::InvalidInput(_)),
        "expected InvalidInput, got {err:?}"
    );

    // Exact 4 GiB file entry on truncated archive must fail closed with IntegrityMismatch
    // (never infinite-loop with `want == 0` on 32-bit targets).
    let tar_4g = base.join("truncated-4g.tar");
    let dst_4g = base.join("dst-4g");
    let mut raw = Vec::new();
    let hdr = build_ustar_header("big.bin", 0o644, 1u64 << 32, 0, b'0', "").unwrap();
    raw.extend_from_slice(&hdr);
    raw.extend_from_slice(&[0u8; TAR_BLOCK]);
    fs::write(&tar_4g, &raw).unwrap();
    let err = extract_tar_to_dir(&tar_4g, &dst_4g, None, |_, _| {})
        .expect_err("must reject truncated 4 GiB entry");
    assert!(
        matches!(err, OptionA2Error::IntegrityMismatch(_)),
        "expected IntegrityMismatch, got {err:?}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn pipelined_sha256_and_tar_roundtrip_match_sequential_across_pool_wraps() {
    let base = std::env::temp_dir().join(format!("mzd-pipe-sha-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    let tar = base.join("large.tar");
    fs::create_dir_all(src.join("a/b/c")).unwrap();

    // > 600 KiB payload across 10+ 64 KiB chunks to exercise buffer pool wraparound heavily!
    let mut big = vec![0u8; 640 * 1024 + 317];
    for (i, b) in big.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 5)) & 0xff) as u8;
    }
    fs::write(src.join("a/b/c/big.bin"), &big).unwrap();
    fs::set_permissions(src.join("a/b/c/big.bin"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(src.join("a/b/exec.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(src.join("a/b/exec.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(src.join("a/empty"), b"").unwrap();
    fs::set_permissions(src.join("a/empty"), fs::Permissions::from_mode(0o666)).unwrap();

    // Direct PipelinedSha256 exact match against sequential Sha256::hash_bytes
    let mut pipe = PipelinedSha256::new(SHA256_POOL_SLOTS);
    for chunk in big.chunks(4099) {
        pipe.update(chunk).unwrap();
    }
    assert_eq!(pipe.finalize().unwrap(), Sha256::hash_bytes(&big));

    let rep = archive_dir_to_tar(&src, &tar, |_, _| {}).expect("pipelined archive");
    // Independent sequential SHA-256 of the produced tar file matches pipelined tar_sha256
    let raw_tar = fs::read(&tar).unwrap();
    assert_eq!(rep.tar_sha256, Sha256::hash_bytes(&raw_tar));
    verify_tar_file_sha256(&tar, rep.tar_sha256, |_, _| {}).expect("pipelined verify");

    let ext =
        extract_tar_to_dir(&tar, &dst, Some(rep.tar_sha256), |_, _| {}).expect("pipelined extract");
    assert_eq!(ext.extracted_files, rep.file_count);
    assert_eq!(ext.extracted_bytes, rep.total_bytes);
    assert_eq!(
        fs::metadata(dst.join("a/b/exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dst.join("a/empty"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o666
    );

    let hashed = hash_dir_tree(&dst, |_, _| {}).unwrap();
    assert_eq!(hashed.tree_sha256, rep.tree_sha256);

    // Post-fsck metadata verifier catches missing file, byte mismatch, and ignores lost+found!
    fs::create_dir_all(dst.join("lost+found")).unwrap();
    let meta_rep = verify_dir_tree_metadata_counts(
        &dst,
        TarTreePolicy::Strict,
        rep.file_count,
        rep.total_bytes,
    )
    .expect("exact metadata count match");
    assert_eq!(meta_rep.file_count, rep.file_count);
    assert_eq!(meta_rep.total_bytes, rep.total_bytes);

    // 1-byte size drift MUST fail closed!
    fs::write(dst.join("a/empty"), b"X").unwrap();
    assert!(matches!(
        verify_dir_tree_metadata_counts(
            &dst,
            TarTreePolicy::Strict,
            rep.file_count,
            rep.total_bytes,
        ),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    // Missing file MUST fail closed!
    fs::remove_file(dst.join("a/empty")).unwrap();
    assert!(matches!(
        verify_dir_tree_metadata_counts(
            &dst,
            TarTreePolicy::Strict,
            rep.file_count,
            rep.total_bytes,
        ),
        Err(OptionA2Error::IntegrityMismatch(_))
    ));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dir_cache_never_relaxes_symlink_escape_or_overwrite_protection() {
    let base = std::env::temp_dir().join(format!("mzd-dircache-sym-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // Case 1: dir `sub/` cached, then symlink `sub -> /etc` MUST fail closed!
    let tar1 = base.join("dir-then-sym.tar");
    let mut raw1 = Vec::new();
    raw1.extend_from_slice(&build_ustar_header("sub/", 0o755, 0, 0, b'5', "").unwrap());
    raw1.extend_from_slice(&build_ustar_header("sub", 0o777, 0, 0, b'2', "other").unwrap());
    raw1.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
    fs::write(&tar1, &raw1).unwrap();
    assert!(extract_tar_to_dir(&tar1, &base.join("dst1"), None, |_, _| {}).is_err());

    // Case 2: symlink `sub -> real`, then dir `sub/` MUST fail closed!
    let tar2 = base.join("sym-then-dir.tar");
    let mut raw2 = Vec::new();
    raw2.extend_from_slice(&build_ustar_header("sub", 0o777, 0, 0, b'2', "real").unwrap());
    raw2.extend_from_slice(&build_ustar_header("sub/", 0o755, 0, 0, b'5', "").unwrap());
    raw2.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
    fs::write(&tar2, &raw2).unwrap();
    assert!(extract_tar_to_dir(&tar2, &base.join("dst2"), None, |_, _| {}).is_err());

    let _ = fs::remove_dir_all(&base);
}
