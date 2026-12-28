// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for streaming POSIX USTAR tar archiving, extraction, path/symlink validation,
//! pipelined SHA-256 hashing, and double-buffered incremental writeback pacing.

#![forbid(unsafe_code)]

use super::extract::extract_tar_to_dir_inner;
use super::header::build_ustar_header;
use super::pipeline::PipelinedSha256;
use super::tree::{
    EntryKind, collect_sorted_entries, validate_extract_relpath, validate_symlink_for_policy,
};
use super::writeback::{WritebackBackend, WritebackPacer};
use super::*;
use crate::OptionA2Error;
use crate::sha256::Sha256;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[derive(Default)]
struct MockWriteback {
    /// Map of `(ino, offset, len)` -> kicked but not yet waited.
    inflight_ranges: BTreeMap<(u64, u64, u64), usize>,
    /// Map of `ino` -> all completed `(offset, len)` slices in order.
    waited_by_ino: BTreeMap<u64, Vec<(u64, u64)>>,
    kicks: usize,
    waits: usize,
    max_concurrent_open_inos: usize,
}

impl WritebackBackend for MockWriteback {
    fn kick_async(&mut self, file: &File, offset: u64, len: u64) {
        let ino = file.metadata().expect("fstat ino").ino();
        assert!(len > 0, "zero-length kick_async");
        let prev = self.inflight_ranges.insert((ino, offset, len), self.kicks);
        assert!(
            prev.is_none(),
            "duplicate kick_async for ({ino}, {offset}, {len})"
        );
        self.kicks += 1;
        let distinct_inos: HashSet<u64> = self.inflight_ranges.keys().map(|&(i, _, _)| i).collect();
        self.max_concurrent_open_inos = self.max_concurrent_open_inos.max(distinct_inos.len());
    }

    fn wait_range(&mut self, file: &File, offset: u64, len: u64) {
        let ino = file.metadata().expect("fstat ino").ino();
        assert!(
            self.inflight_ranges.remove(&(ino, offset, len)).is_some(),
            "wait_range without prior kick_async for ({ino}, {offset}, {len})"
        );
        self.waits += 1;
        self.waited_by_ino
            .entry(ino)
            .or_default()
            .push((offset, len));
    }
}

fn seed_writeback_pacer_fixture(src: &Path) {
    fs::create_dir_all(src.join("small")).unwrap();
    fs::create_dir_all(src.join("big")).unwrap();
    fs::create_dir_all(src.join("ro_dir")).unwrap();

    // 1. 72 tiny files (> max_batch_files=16) exercising FD-cap batch rotation.
    for i in 0..72u32 {
        fs::write(
            src.join(format!("small/f-{i:03}.txt")),
            format!("tiny-payload-{i:04}-data").as_bytes(),
        )
        .unwrap();
    }
    // 2. Empty file (`size == 0`) — must never emit zero-length kicks/waits.
    fs::write(src.join("small/empty.bin"), b"").unwrap();
    // 3. Exact-batch-multiple file (`2 * 64 KiB = 128 KiB`).
    fs::write(
        src.join("big/exact_two_batches.bin"),
        vec![0xA5u8; 128 * 1024],
    )
    .unwrap();
    // 4. Non-multiple multi-batch file (`3 * 64 KiB + 17,321 B = 213,929 B`).
    let mut odd_big = vec![0u8; 3 * 64 * 1024 + 17_321];
    for (idx, b) in odd_big.iter_mut().enumerate() {
        *b = (idx % 251) as u8;
    }
    fs::write(src.join("big/non_multiple.bin"), &odd_big).unwrap();
    // 5. Read-only regular file inside a directory whose mode will be tightened to 0o555.
    fs::write(src.join("ro_dir/const.bin"), vec![0x3Cu8; 9_000]).unwrap();
    fs::set_permissions(
        src.join("ro_dir/const.bin"),
        fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    fs::set_permissions(src.join("ro_dir"), fs::Permissions::from_mode(0o555)).unwrap();
}

fn assert_contiguous_writeback_coverage(dst_mock: &Path, backend: &MockWriteback) {
    let mut checked_non_empty = 0usize;
    for entry in collect_sorted_entries(dst_mock, TarTreePolicy::OsRootfs).unwrap() {
        if let EntryKind::File { size } = entry.kind {
            let ino = fs::symlink_metadata(&entry.abs_path).unwrap().ino();
            if size == 0 {
                assert!(
                    !backend.waited_by_ino.contains_key(&ino),
                    "empty file must not be scheduled for writeback"
                );
            } else {
                let mut slices = backend
                    .waited_by_ino
                    .get(&ino)
                    .expect("non-empty file must be waited")
                    .clone();
                slices.sort_by_key(|&(off, _)| off);
                let mut cursor = 0u64;
                for (off, len) in slices {
                    assert_eq!(
                        off, cursor,
                        "gap or overlap in writeback slices for {}",
                        entry.rel_posix
                    );
                    cursor += len;
                }
                assert_eq!(
                    cursor, size,
                    "incomplete writeback coverage for {}",
                    entry.rel_posix
                );
                checked_non_empty += 1;
            }
        }
    }
    assert_eq!(checked_non_empty, 75);
}

fn assert_monotonic_progress(progress: &[(u64, u64)], expected_total: u64) {
    assert_eq!(progress.first().copied(), Some((0, expected_total)));
    assert_eq!(
        progress.last().copied(),
        Some((expected_total, expected_total))
    );
    let mut prev_done = 0u64;
    let mut distinct_done = HashSet::new();
    for &(done, total) in progress {
        assert_eq!(total, expected_total);
        assert!(done <= total);
        assert!(
            done >= prev_done,
            "committed progress regressed: {done} < {prev_done}"
        );
        prev_done = done;
        distinct_done.insert(done);
    }
    assert!(
        distinct_done.len() >= 10,
        "expected smooth intermediate progress points, got {}",
        distinct_done.len()
    );
}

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
}

#[test]
fn os_rootfs_policy_allows_internal_abs_symlinks_while_strict_rejects() {
    let base = std::env::temp_dir().join(format!("mzd-tar-osrootfs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("rootfs_src");
    let dst = base.join("rootfs_dst");
    let tar = base.join("slot.tar");

    fs::create_dir_all(src.join("lib/arm-linux-gnueabihf")).unwrap();
    fs::create_dir_all(src.join("usr/sbin")).unwrap();
    fs::create_dir_all(src.join("var/run")).unwrap();
    fs::write(
        src.join("lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"),
        b"ld",
    )
    .unwrap();
    // Exact 3 absolute symlinks encountered on real Linux 7 rootfs bundles (P0-4):
    symlink(
        "/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3",
        src.join("lib/ld-linux-armhf.so.3"),
    )
    .unwrap();
    symlink(
        "/usr/libexec/bluetooth/bluetoothd",
        src.join("usr/sbin/bluetoothd"),
    )
    .unwrap();
    symlink("/run/dbus", src.join("var/run/dbus")).unwrap();

    // Strict policy MUST reject absolute symlinks (protects Stock p1 RelFS backup/restore).
    assert!(archive_dir_to_tar(&src, &tar, |_, _| {}).is_err());

    // OsRootfs policy MUST round-trip them cleanly with exact tree SHA-256 parity!
    let rep = archive_dir_to_tar_with_policy(&src, &tar, TarTreePolicy::OsRootfs, |_, _| {})
        .expect("archive OsRootfs");
    extract_tar_to_dir_with_policy(
        &tar,
        &dst,
        Some(rep.tar_sha256),
        TarTreePolicy::OsRootfs,
        |_, _| {},
    )
    .expect("extract OsRootfs");
    let verify = hash_dir_tree_with_policy(&dst, TarTreePolicy::OsRootfs, |_, _| {}).expect("hash");
    assert_eq!(verify.tree_sha256, rep.tree_sha256);
    assert_eq!(
        fs::read_link(dst.join("lib/ld-linux-armhf.so.3")).unwrap(),
        PathBuf::from("/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3")
    );

    // Escaping absolute symlink MUST still be rejected under OsRootfs!
    assert!(
        validate_symlink_for_policy(
            Path::new("a/link"),
            "/../../escape",
            TarTreePolicy::OsRootfs
        )
        .is_err()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn os_rootfs_tar_extract_supports_pax_hardlinks_and_skips_dev_nodes_while_strict_rejects() {
    let base = std::env::temp_dir().join(format!("mzd-tar-pax-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let tar_path = base.join("rootfs.tar");

    // Assemble a valid USTAR tar containing PAX 'x' header, regular file, hardlink '1', and char dev '3'.
    let mut raw = Vec::new();
    let push_block = |out: &mut Vec<u8>, data: &[u8]| {
        out.extend_from_slice(data);
        let rem = data.len() % TAR_BLOCK;
        if rem != 0 {
            out.resize(out.len() + (TAR_BLOCK - rem), 0u8);
        }
    };

    let pax_val = "path=bin/busybox\n";
    let pax_rec = format!("{} {pax_val}", pax_val.len() + 3);
    let pax_hdr = build_ustar_header(
        "PaxHeaders/busybox",
        0o644,
        pax_rec.len() as u64,
        0,
        b'x',
        "",
    )
    .unwrap();
    raw.extend_from_slice(&pax_hdr);
    push_block(&mut raw, pax_rec.as_bytes());

    let bb_data = b"ELF-BUSYBOX";
    let bb_hdr =
        build_ustar_header("placeholder", 0o755, bb_data.len() as u64, 0, b'0', "").unwrap();
    raw.extend_from_slice(&bb_hdr);
    push_block(&mut raw, bb_data);

    let hl_hdr = build_ustar_header("bin/sh", 0o755, 0, 0, b'1', "bin/busybox").unwrap();
    raw.extend_from_slice(&hl_hdr);

    let dev_hdr = build_ustar_header("dev/null", 0o666, 0, 0, b'3', "").unwrap();
    raw.extend_from_slice(&dev_hdr);

    raw.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
    fs::write(&tar_path, &raw).unwrap();

    assert_eq!(
        validate_tar_file_header(&tar_path).unwrap(),
        raw.len() as u64
    );

    // Strict policy MUST reject hardlink/device entries!
    let strict_dst = base.join("strict");
    assert!(extract_tar_to_dir(&tar_path, &strict_dst, None, |_, _| {}).is_err());

    // OsRootfs policy MUST extract PAX-renamed file + hardlink and cleanly skip dev/null!
    let os_dst = base.join("os");
    let rep = extract_tar_to_dir_with_policy(
        &tar_path,
        &os_dst,
        None,
        TarTreePolicy::OsRootfs,
        |_, _| {},
    )
    .expect("OsRootfs extract");
    assert_eq!(rep.extracted_files, 2);
    assert_eq!(fs::read(os_dst.join("bin/busybox")).unwrap(), bb_data);
    assert_eq!(fs::read(os_dst.join("bin/sh")).unwrap(), bb_data);
    assert!(!os_dst.join("dev/null").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn extract_rejects_u32_wrapping_metadata_sizes_fail_closed() {
    let base = std::env::temp_dir().join(format!("mzd-tar-u32-wrap-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let wrapped_len = (1u64 << 32) + 32;
    for (label, typeflag) in [("gnu_longname", b'L'), ("pax_ext", b'x')] {
        let tar_path = base.join(format!("{label}.tar"));
        let dst = base.join(format!("dst-{label}"));
        let mut raw = Vec::new();
        let hdr = build_ustar_header("././@LongLink", 0o644, wrapped_len, 0, typeflag, "").unwrap();
        raw.extend_from_slice(&hdr);
        raw.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
        fs::write(&tar_path, &raw).unwrap();

        let err = extract_tar_to_dir_with_policy(
            &tar_path,
            &dst,
            None,
            TarTreePolicy::OsRootfs,
            |_, _| {},
        )
        .expect_err("must reject 32-bit-wrapping metadata size");
        assert!(
            matches!(err, OptionA2Error::InvalidInput(_)),
            "expected InvalidInput for {label}, got {err:?}"
        );
    }

    // Exact 4 GiB file entry on truncated archive must fail closed with IntegrityMismatch
    // (never infinite-loop with `want == 0` on 32-bit targets).
    let tar_4g = base.join("truncated-4g.tar");
    let dst_4g = base.join("dst-4g");
    let mut raw = Vec::new();
    let hdr = build_ustar_header("big.bin", 0o644, 1u64 << 32, 0, b'0', "").unwrap();
    raw.extend_from_slice(&hdr);
    raw.extend_from_slice(&[0u8; TAR_BLOCK]);
    fs::write(&tar_4g, &raw).unwrap();
    let err =
        extract_tar_to_dir_with_policy(&tar_4g, &dst_4g, None, TarTreePolicy::OsRootfs, |_, _| {})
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

#[test]
fn incremental_writeback_pacer_covers_all_bytes_double_buffered_and_monotonic() {
    let base = std::env::temp_dir().join(format!(
        "mzd-tar-wb-pacer-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("src");
    seed_writeback_pacer_fixture(&src);

    let tar_path = base.join("rootfs.tar");
    let archived =
        archive_dir_to_tar_with_policy(&src, &tar_path, TarTreePolicy::OsRootfs, |_, _| {})
            .expect("archive_dir_to_tar_with_policy");

    // Extract with mock pacer (`batch_bytes = 64 KiB`, `max_batch_files = 16`).
    let dst_mock = base.join("dst_mock");
    let mut pacer = Some(WritebackPacer::with_limits(
        MockWriteback::default(),
        64 * 1024,
        16,
    ));
    let mut progress: Vec<(u64, u64)> = Vec::new();
    let ext_mock = extract_tar_to_dir_inner(
        &tar_path,
        &dst_mock,
        Some(archived.tar_sha256),
        TarTreePolicy::OsRootfs,
        &mut pacer,
        |done, total| progress.push((done, total)),
    )
    .expect("incremental mock extract");

    let pacer = pacer.unwrap();
    assert_eq!(pacer.pending_bytes(), 0);
    assert!(pacer.backend.inflight_ranges.is_empty());
    assert_eq!(pacer.backend.kicks, pacer.backend.waits);
    assert!(
        pacer.backend.kicks >= 75,
        "expected kicks for all non-empty files + mid-file chunks, got {}",
        pacer.backend.kicks
    );
    // Concurrent open FDs in pacer MUST stay bounded by `<= 2 * max_batch_files`.
    assert!(
        pacer.backend.max_concurrent_open_inos <= 32,
        "exceeded FD cap: max_concurrent_open_inos={}",
        pacer.backend.max_concurrent_open_inos
    );

    assert_contiguous_writeback_coverage(&dst_mock, &pacer.backend);
    assert_monotonic_progress(&progress, archived.tar_bytes);

    // Real OS `TarWritebackMode::Incremental` matches `Disabled` bit-for-bit (`tree_sha256` & `tar_sha256`)!
    let dst_inc = base.join("dst_inc");
    let ext_inc = extract_tar_to_dir_with_writeback(
        &tar_path,
        &dst_inc,
        Some(archived.tar_sha256),
        TarTreePolicy::OsRootfs,
        TarWritebackMode::Incremental,
        |_, _| {},
    )
    .expect("OS incremental extract");
    assert_eq!(ext_inc.tar_sha256, ext_mock.tar_sha256);
    assert_eq!(ext_inc.extracted_files, ext_mock.extracted_files);
    assert_eq!(ext_inc.extracted_bytes, ext_mock.extracted_bytes);
    let hashed_mock =
        hash_dir_tree_with_policy(&dst_mock, TarTreePolicy::OsRootfs, |_, _| {}).unwrap();
    let hashed_inc =
        hash_dir_tree_with_policy(&dst_inc, TarTreePolicy::OsRootfs, |_, _| {}).unwrap();
    assert_eq!(hashed_mock.tree_sha256, archived.tree_sha256);
    assert_eq!(hashed_inc.tree_sha256, archived.tree_sha256);

    // Restore write bit before removing temp test dir so macOS/Linux cleanup always succeeds.
    for root in [&src, &dst_mock, &dst_inc] {
        let _ = fs::set_permissions(root.join("ro_dir"), fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_dir_all(&base);
}
