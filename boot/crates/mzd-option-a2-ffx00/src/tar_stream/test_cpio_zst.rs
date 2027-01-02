// SPDX-License-Identifier: GPL-3.0-or-later
//! Comprehensive streaming multi-frame Zstd + hardlink-preserving SVR4 `newc` CPIO extraction,
//! verification, bomb-guard, device-allowlist, and `stage_os_into_dir` integration tests.

#![forbid(unsafe_code)]

use super::cpio_zst::extract_cpio_zst_with_limits;
use super::{TarWritebackMode, extract_cpio_zst_to_dir_with_writeback, verify_cpio_zst_file};
use crate::cpio::{
    CPIO_MODE_DIR, CPIO_MODE_REG_EXEC, CPIO_MODE_REG_RO, CpioEntry, append_newc_entry,
    build_newc_archive, concat_pad_len,
};
use crate::sha256::Sha256;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static CPIO_ZST_SEQ: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = CPIO_ZST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mzd-cpio-zst-ut-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct RawNewc<'a> {
    ino: u32,
    mode: u32,
    nlink: u32,
    rdevmajor: u32,
    rdevminor: u32,
    name: &'a str,
    data: &'a [u8],
}

/// Build an arbitrary SVR4 `newc` entry with explicit `ino`, `mode`, `nlink`, `rdev`, and payload.
fn push_raw_newc_entry(out: &mut Vec<u8>, e: RawNewc<'_>) {
    let name_bytes = e.name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        e.ino,
        e.mode,
        0u32,
        0u32,
        e.nlink,
        0u32,
        e.data.len() as u32,
        0u32,
        0u32,
        e.rdevmajor,
        e.rdevminor,
        namesize as u32,
        0u32,
    );
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(e.data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn push_newc(out: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    push_raw_newc_entry(
        out,
        RawNewc {
            ino,
            mode,
            nlink,
            rdevmajor: 0,
            rdevminor: 0,
            name,
            data,
        },
    );
}

fn push_trailer(out: &mut Vec<u8>) {
    append_newc_entry(out, 0, 0, 1, "TRAILER!!!", &[]).unwrap();
}

/// Build a pure-Rust RFC 8878 Zstandard frame using Raw_Block(s) (no external `zstd` required).
fn build_raw_zstd_frame(payload: &[u8], window_descriptor: Option<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
    if let Some(wd) = window_descriptor {
        // Non-single-segment, no FCS, no dict, no checksum: FHD = 0x00, followed by Window_Descriptor.
        out.push(0x00);
        out.push(wd);
    } else {
        // Single_Segment=1, FCS_Flag=2 (4-byte FCS), no dict, no checksum: FHD = (2 << 6) | (1 << 5) = 0xA0.
        out.push(0xA0);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    if payload.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00]); // Last_Block=1, Raw_Block=0, size=0
        return out;
    }
    let chunk_max = 65536usize;
    let mut off = 0usize;
    while off < payload.len() {
        let end = (off + chunk_max).min(payload.len());
        let chunk = &payload[off..end];
        let last = u32::from(end == payload.len());
        let bh: u32 = last | ((chunk.len() as u32) << 3); // block_type = 0 (Raw_Block)
        out.push((bh & 0xff) as u8);
        out.push(((bh >> 8) & 0xff) as u8);
        out.push(((bh >> 16) & 0xff) as u8);
        out.extend_from_slice(chunk);
        off = end;
    }
    out
}

/// Build a pure-Rust RFC 8878 Zstandard frame containing one or more RLE_Block chunks (bomb testing).
fn build_rle_zstd_frame(byte_val: u8, repeat_len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x28, 0xb5, 0x2f, 0xfd]);
    // Non-single-segment, no FCS, 64 KiB window (wd=6<<3) so 64 KiB RLE blocks are RFC-valid
    // and our streaming bomb guard trips the 32 KiB uncompressed cap mid-stream.
    out.push(0x00);
    out.push(6 << 3);
    let mut rem = repeat_len;
    while rem > 0 {
        let take = rem.min(65536);
        rem -= take;
        let last = u32::from(rem == 0);
        let bh: u32 = last | (1 << 1) | ((take as u32) << 3); // block_type = 1 (RLE_Block)
        out.push((bh & 0xff) as u8);
        out.push(((bh >> 8) & 0xff) as u8);
        out.push(((bh >> 16) & 0xff) as u8);
        out.push(byte_val);
    }
    out
}

fn try_compress_with_zstd_cli(input: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("zstd")
        .args(["-19", "-T1", "--zstd=wlog=21", "-q", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(input).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn build_three_frame_hardlink_cpios(dri_payload: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // Frame 1: root `.`, dirs, benign dev/console (5:1) & dev/null (1:3), GNU cpio payload-on-last
    // hardlink pair (etnaviv_dri.so size=0 -> imx-drm_dri.so size=N), payload-on-first read-only
    // hardlink pair (0o444), symlinks (relative & rootfs-internal absolute), and base file.
    let mut cpio1 = Vec::new();
    push_newc(&mut cpio1, 1, CPIO_MODE_DIR, 2, ".", &[]);
    push_newc(&mut cpio1, 2, CPIO_MODE_DIR, 2, "dev", &[]);
    push_raw_newc_entry(
        &mut cpio1,
        RawNewc {
            ino: 3,
            mode: 0o020_600,
            nlink: 1,
            rdevmajor: 5,
            rdevminor: 1,
            name: "dev/console",
            data: &[],
        },
    );
    push_raw_newc_entry(
        &mut cpio1,
        RawNewc {
            ino: 4,
            mode: 0o020_666,
            nlink: 1,
            rdevmajor: 1,
            rdevminor: 3,
            name: "dev/null",
            data: &[],
        },
    );
    push_newc(&mut cpio1, 5, CPIO_MODE_DIR, 2, "usr/lib/dri", &[]);
    push_newc(
        &mut cpio1,
        210,
        CPIO_MODE_REG_EXEC,
        2,
        "usr/lib/dri/etnaviv_dri.so",
        &[],
    );
    push_newc(
        &mut cpio1,
        210,
        CPIO_MODE_REG_EXEC,
        2,
        "usr/lib/dri/imx-drm_dri.so",
        dri_payload,
    );
    push_newc(&mut cpio1, 211, CPIO_MODE_REG_RO, 2, "etc/ro-link-a", &[]);
    push_newc(
        &mut cpio1,
        211,
        CPIO_MODE_REG_RO,
        2,
        "etc/ro-link-b",
        b"readonly-shared-payload",
    );
    push_newc(
        &mut cpio1,
        212,
        0o100_644,
        2,
        "etc/first-a",
        b"first-carries-data",
    );
    push_newc(&mut cpio1, 212, 0o100_644, 2, "etc/first-b", &[]);
    push_newc(&mut cpio1, 213, 0o100_644, 1, "etc/version", b"base-v1\n");
    push_newc(&mut cpio1, 214, 0o120_777, 1, "bin/sh", b"busybox");
    push_newc(
        &mut cpio1,
        215,
        0o120_777,
        1,
        "usr/bin/ld-link",
        b"/lib/ld-linux-armhf.so.3",
    );
    push_trailer(&mut cpio1);
    while !cpio1.len().is_multiple_of(512) {
        cpio1.push(0);
    }

    // Frame 2: reuses ino=210 (must NOT collide with Frame 1's hardlink table!), overwrites
    // `etc/version` and `etc/first-a` (must NOT mutate sibling `etc/first-b`!).
    let mut cpio2 = Vec::new();
    push_newc(&mut cpio2, 210, 0o100_644, 2, "opt/frame2-a", &[]);
    push_newc(
        &mut cpio2,
        210,
        0o100_644,
        2,
        "opt/frame2-b",
        b"frame2-independent-inode",
    );
    push_newc(
        &mut cpio2,
        300,
        0o100_644,
        1,
        "etc/version",
        b"overlay-v2\n",
    );
    push_newc(
        &mut cpio2,
        301,
        0o100_644,
        1,
        "etc/first-a",
        b"overwritten-only-a",
    );
    push_trailer(&mut cpio2);

    let cpio3 = build_newc_archive(&[CpioEntry {
        name: "bin/mzd-guest",
        mode: CPIO_MODE_REG_EXEC,
        data: b"GUEST_BIN_BYTES",
    }])
    .unwrap();

    (cpio1, cpio2, cpio3)
}

fn encode_frame(cpio: &[u8]) -> Vec<u8> {
    try_compress_with_zstd_cli(cpio).unwrap_or_else(|| build_raw_zstd_frame(cpio, None))
}

fn assert_extracted_hardlinks_and_overlays(dst: &std::path::Path, dri_payload: &[u8]) {
    assert!(!dst.join("dev/console").exists());
    assert!(!dst.join("dev/null").exists());
    assert!(dst.join("dev").is_dir());

    let dri_a = fs::symlink_metadata(dst.join("usr/lib/dri/etnaviv_dri.so")).unwrap();
    let dri_b = fs::symlink_metadata(dst.join("usr/lib/dri/imx-drm_dri.so")).unwrap();
    assert_eq!(dri_a.ino(), dri_b.ino(), "DRI drivers must share 1 inode");
    assert_eq!(dri_a.nlink(), 2);
    assert_eq!(dri_a.mode() & 0o777, 0o755);
    assert_eq!(
        fs::read(dst.join("usr/lib/dri/etnaviv_dri.so")).unwrap(),
        dri_payload
    );

    let ro_a = fs::symlink_metadata(dst.join("etc/ro-link-a")).unwrap();
    let ro_b = fs::symlink_metadata(dst.join("etc/ro-link-b")).unwrap();
    assert_eq!(ro_a.ino(), ro_b.ino());
    assert_eq!(ro_a.mode() & 0o777, 0o444);
    assert_eq!(
        fs::read(dst.join("etc/ro-link-a")).unwrap(),
        b"readonly-shared-payload"
    );

    let f2_a = fs::symlink_metadata(dst.join("opt/frame2-a")).unwrap();
    let f2_b = fs::symlink_metadata(dst.join("opt/frame2-b")).unwrap();
    assert_eq!(f2_a.ino(), f2_b.ino());
    assert_ne!(f2_a.ino(), dri_a.ino());
    assert_eq!(
        fs::read(dst.join("opt/frame2-a")).unwrap(),
        b"frame2-independent-inode"
    );

    let first_a = fs::symlink_metadata(dst.join("etc/first-a")).unwrap();
    let first_b = fs::symlink_metadata(dst.join("etc/first-b")).unwrap();
    assert_ne!(first_a.ino(), first_b.ino());
    assert_eq!(
        fs::read(dst.join("etc/first-a")).unwrap(),
        b"overwritten-only-a"
    );
    assert_eq!(
        fs::read(dst.join("etc/first-b")).unwrap(),
        b"first-carries-data"
    );

    assert_eq!(fs::read(dst.join("etc/version")).unwrap(), b"overlay-v2\n");
    assert_eq!(
        fs::read(dst.join("bin/mzd-guest")).unwrap(),
        b"GUEST_BIN_BYTES"
    );
    assert_eq!(
        fs::read_link(dst.join("bin/sh")).unwrap(),
        PathBuf::from("busybox")
    );
    assert_eq!(
        fs::read_link(dst.join("usr/bin/ld-link")).unwrap(),
        PathBuf::from("/lib/ld-linux-armhf.so.3")
    );
}

#[test]
fn multi_frame_zero_gap_zstd_and_hardlinks_extract_and_verify() {
    let tmp = TempDir::new("multiframe-hardlinks");
    let dri_payload = b"MESA_ETNAVIV_SHARED_BLOB_0123456789".repeat(64);
    let (cpio1, cpio2, cpio3) = build_three_frame_hardlink_cpios(&dri_payload);
    let (f1, f2, f3) = (
        encode_frame(&cpio1),
        encode_frame(&cpio2),
        encode_frame(&cpio3),
    );
    let combined = [f1.as_slice(), f2.as_slice(), f3.as_slice()].concat();

    let archive_path = tmp.path().join("guest-initramfs.cpio.zst");
    fs::write(&archive_path, &combined).unwrap();
    let expected_sha = Sha256::hash_bytes(&combined);

    let vrep = verify_cpio_zst_file(&archive_path, Some(expected_sha))
        .expect("verify_cpio_zst_file must accept valid 3-frame zero-gap archive");
    assert_eq!(vrep.frame_count, 3);
    assert_eq!(vrep.archive_sha256, expected_sha);
    assert_eq!(vrep.hardlinks_linked, 4);

    let dst = tmp.path().join("rootfs");
    let mut progress_points = Vec::new();
    let erep = extract_cpio_zst_to_dir_with_writeback(
        &archive_path,
        &dst,
        Some(expected_sha),
        TarWritebackMode::Incremental,
        |done, total| progress_points.push((done, total)),
    )
    .expect("extract 3-frame zero-gap archive");
    assert_eq!(erep.frame_count, 3);
    assert_eq!(erep.archive_sha256, expected_sha);
    assert_eq!(erep.hardlinks_linked, 4);
    assert_eq!(
        progress_points.first().copied(),
        Some((0, combined.len() as u64))
    );
    assert_eq!(
        progress_points.last().copied(),
        Some((combined.len() as u64, combined.len() as u64))
    );
    assert!(progress_points.windows(2).all(|w| w[0].0 <= w[1].0));

    assert_extracted_hardlinks_and_overlays(&dst, &dri_payload);
    fn count_regular_files(dir: &Path) -> usize {
        let mut n = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                n += count_regular_files(&entry.path());
            } else if ft.is_file() {
                n += 1;
            }
        }
        n
    }
    assert_eq!(count_regular_files(&dst), 10);
}

#[test]
fn legacy_mixed_zstd_plus_raw_cpio_extracts_and_sha_mismatch_fails_closed() {
    let tmp = TempDir::new("mixed-and-sha");
    let dri_payload = b"MESA_ETNAVIV_SHARED_BLOB_0123456789".repeat(8);
    let (cpio1, _, cpio3) = build_three_frame_hardlink_cpios(&dri_payload);
    let f1 = encode_frame(&cpio1);

    // Legacy mixed format: `[zstd frame][4-byte NUL pad][raw 070701 CPIO]`.
    let mut mixed = f1;
    mixed.resize(mixed.len() + concat_pad_len(mixed.len()), 0);
    mixed.extend_from_slice(&cpio3);
    let mixed_path = tmp.path().join("legacy-mixed.cpio.zst");
    fs::write(&mixed_path, &mixed).unwrap();
    let dst_mixed = tmp.path().join("rootfs-mixed");
    let mrep = extract_cpio_zst_to_dir_with_writeback(
        &mixed_path,
        &dst_mixed,
        None,
        TarWritebackMode::Disabled,
        |_, _| {},
    )
    .expect("mixed zstd + raw CPIO must extract cleanly");
    assert_eq!(mrep.frame_count, 2);
    assert_eq!(
        fs::read(dst_mixed.join("bin/mzd-guest")).unwrap(),
        b"GUEST_BIN_BYTES"
    );
    assert_eq!(
        fs::read(dst_mixed.join("etc/version")).unwrap(),
        b"base-v1\n"
    );

    // SHA-256 mismatch MUST fail closed.
    let bad_sha = crate::sha256::Digest([0xAA; 32]);
    let sha_err = extract_cpio_zst_to_dir_with_writeback(
        &mixed_path,
        &tmp.path().join("bad-sha"),
        Some(bad_sha),
        TarWritebackMode::Disabled,
        |_, _| {},
    )
    .expect_err("wrong SHA-256 must fail closed");
    assert!(
        sha_err.to_string().contains("SHA-256 mismatch"),
        "got: {sha_err}"
    );
}

#[test]
fn cpio_zst_rejects_bombs_oversized_window_bad_checksum_traversal_and_unsafe_devices() {
    let tmp = TempDir::new("adversarial");

    // 1. Decompression bomb (RLE frame expanding past cap) MUST fail closed.
    let bomb = build_rle_zstd_frame(0x00, 128 * 1024);
    let bomb_path = tmp.path().join("bomb.cpio.zst");
    fs::write(&bomb_path, &bomb).unwrap();
    let bomb_err = extract_cpio_zst_with_limits(
        &bomb_path,
        &tmp.path().join("out-bomb"),
        None,
        32 * 1024,
        1024 * 1024,
        |_, _| {},
    )
    .expect_err("decompression bomb must fail closed");
    assert!(
        bomb_err.to_string().contains("safety cap"),
        "got: {bomb_err}"
    );

    // 2. Oversized Zstd window header (exponent=15 -> 32 MiB > 16 MiB cap) fails before alloc.
    let small_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/ok",
        mode: CPIO_MODE_REG_RO,
        data: b"ok",
    }])
    .unwrap();
    let huge_win = build_raw_zstd_frame(&small_cpio, Some(15 << 3)); // 1 << (10 + 15) = 32 MiB
    let huge_win_path = tmp.path().join("huge-win.cpio.zst");
    fs::write(&huge_win_path, &huge_win).unwrap();
    let win_err = verify_cpio_zst_file(&huge_win_path, None)
        .expect_err("oversized zstd window must fail closed");
    assert!(
        win_err.to_string().to_ascii_lowercase().contains("window"),
        "got: {win_err}"
    );

    // 3. Corrupted Zstd XXH64 content checksum (when zstd CLI is available) MUST fail closed.
    if let Some(mut zst) = try_compress_with_zstd_cli(&small_cpio) {
        let last = zst.len() - 1;
        zst[last] ^= 0xFF;
        let bad_ck_path = tmp.path().join("bad-cksum.cpio.zst");
        fs::write(&bad_ck_path, &zst).unwrap();
        let ck_err = verify_cpio_zst_file(&bad_ck_path, None)
            .expect_err("corrupted zstd content checksum must fail closed");
        assert!(ck_err.to_string().contains("checksum"), "got: {ck_err}");
    }

    // 4. Truncated Zstd frame MUST fail closed.
    let valid_zst = build_raw_zstd_frame(&small_cpio, None);
    let trunc_path = tmp.path().join("trunc.cpio.zst");
    fs::write(&trunc_path, &valid_zst[..valid_zst.len() - 8]).unwrap();
    assert!(verify_cpio_zst_file(&trunc_path, None).is_err());

    // 5. Path traversal (`../escape`), absolute path (`/etc/evil`), and escaping symlink.
    let mut trav = Vec::new();
    push_newc(&mut trav, 1, 0o100_644, 1, "../escape", b"x");
    push_trailer(&mut trav);
    let trav_path = tmp.path().join("trav.cpio.zst");
    fs::write(&trav_path, build_raw_zstd_frame(&trav, None)).unwrap();
    assert!(verify_cpio_zst_file(&trav_path, None).is_err());

    let mut abs_cpio = Vec::new();
    push_newc(&mut abs_cpio, 1, 0o100_644, 1, "/etc/evil", b"x");
    push_trailer(&mut abs_cpio);
    let abs_path = tmp.path().join("abs.cpio.zst");
    fs::write(&abs_path, build_raw_zstd_frame(&abs_cpio, None)).unwrap();
    assert!(verify_cpio_zst_file(&abs_path, None).is_err());

    let mut esc_sym = Vec::new();
    push_newc(
        &mut esc_sym,
        1,
        0o120_777,
        1,
        "etc/bad",
        b"../../etc/shadow",
    );
    push_trailer(&mut esc_sym);
    let esc_sym_path = tmp.path().join("esc-sym.cpio.zst");
    fs::write(&esc_sym_path, build_raw_zstd_frame(&esc_sym, None)).unwrap();
    assert!(verify_cpio_zst_file(&esc_sym_path, None).is_err());

    // 6. Unsafe device/FIFO/socket nodes MUST fail closed (only dev/console 5:1 and dev/null 1:3 allowed).
    let unsafe_nodes: [(&str, u32, u32, u32, &[u8]); 5] = [
        ("dev/mem", 0o020_600, 1, 1, &[]),
        ("dev/console", 0o020_600, 5, 2, &[]),
        ("dev/null", 0o020_666, 1, 3, b"nonzero"),
        ("dev/mmcblk0", 0o060_600, 179, 0, &[]),
        ("run/bad.fifo", 0o010_644, 0, 0, &[]),
    ];
    for (idx, (name, mode, rmaj, rmin, data)) in unsafe_nodes.iter().enumerate() {
        let mut bad_dev = Vec::new();
        push_raw_newc_entry(
            &mut bad_dev,
            RawNewc {
                ino: 1,
                mode: *mode,
                nlink: 1,
                rdevmajor: *rmaj,
                rdevminor: *rmin,
                name,
                data,
            },
        );
        push_trailer(&mut bad_dev);
        let p = tmp.path().join(format!("bad-dev-{idx}.cpio.zst"));
        fs::write(&p, build_raw_zstd_frame(&bad_dev, None)).unwrap();
        assert!(
            verify_cpio_zst_file(&p, None).is_err(),
            "unsafe node {name} (mode=0o{mode:o} rdev={rmaj}:{rmin}) must fail closed"
        );
    }
}

fn make_synthetic_kernel_and_dtb_bytes() -> (Vec<u8>, Vec<u8>) {
    let mut zimage = vec![0x5Au8; 4096];
    let zlen = zimage.len() as u32;
    zimage[0x24..0x28].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    zimage[0x28..0x2C].copy_from_slice(&0u32.to_le_bytes());
    zimage[0x2C..0x30].copy_from_slice(&zlen.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    (zimage, dtb)
}

#[test]
fn stage_os_into_dir_with_initramfs_cpio_zst_records_initramfs_sha_and_preserves_hardlinks() {
    use crate::WriteSafetyAuth;
    use crate::path_a::tests::write_stored_test_zip;
    use crate::path_a::{SingleSlotUpdateOptions, execute_single_slot_update};
    use mzd_boot_layout::mzb1::Mzb1ControlBlock;
    use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;
    use mzd_boot_layout::os_meta::{OS_META_REL_PATH, load_os_meta};
    use mzd_boot_menu::mzd_boot_kexec::kexec::BUNDLE_README_TEXT;

    let tmp = TempDir::new("stage-initramfs-rootfs");
    let p4 = tmp.path().join("p4");
    let p3 = tmp.path().join("p3");
    let boot1 = tmp.path().join("boot1.img");
    let ffx00 = tmp.path().join("ffx00.img");
    fs::create_dir_all(&p4).unwrap();
    fs::create_dir_all(&p3).unwrap();
    fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();
    fs::write(&ffx00, vec![0xFEu8; 22_908_928]).unwrap();
    let init_blk = Mzb1ControlBlock {
        seq: 1,
        stage2_part_num: 3,
        os_part_num: 4,
        p3_start_lba: 2_500_000,
        p3_sectors: 32_768,
        p4_start_lba: 2_532_768,
        p4_sectors: 4_000_000,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_atomic_to_boot1(&boot1, &init_blk, true).unwrap();
    let (zimage, dtb) = make_synthetic_kernel_and_dtb_bytes();

    let mut base_cpio = Vec::new();
    push_newc(&mut base_cpio, 1, CPIO_MODE_DIR, 2, "usr/lib/dri", &[]);
    push_newc(
        &mut base_cpio,
        10,
        CPIO_MODE_REG_EXEC,
        2,
        "usr/lib/dri/etnaviv_dri.so",
        &[],
    );
    push_newc(
        &mut base_cpio,
        10,
        CPIO_MODE_REG_EXEC,
        2,
        "usr/lib/dri/imx-drm_dri.so",
        b"SHARED_DRI_DATA",
    );
    push_trailer(&mut base_cpio);
    let ov_cpio = build_newc_archive(&[CpioEntry {
        name: "bin/mzd-guest",
        mode: CPIO_MODE_REG_EXEC,
        data: b"GUEST_ELF_PAYLOAD",
    }])
    .unwrap();
    let mut unified = build_raw_zstd_frame(&base_cpio, None);
    unified.extend_from_slice(&build_raw_zstd_frame(&ov_cpio, None));
    let k_sha = Sha256::hash_bytes(&zimage);
    let d_sha = Sha256::hash_bytes(&dtb);
    let ir_sha = Sha256::hash_bytes(&unified);
    let manifest = format!(
        "schema = 2\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0-rc8\"\nboard = \"mazda-gen1-imx6q\"\ncmdline = \"console=ttymxc1,115200\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\"os/initramfs.cpio.zst\" = \"{ir_sha}\"\n"
    );
    let bundle_path = tmp.path().join("greenlight-2.0.0-rc8.mzd");
    write_stored_test_zip(
        &bundle_path,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &zimage),
            ("os/board.dtb", &dtb),
            ("os/initramfs.cpio.zst", &unified),
        ],
    );

    let update_opts = SingleSlotUpdateOptions {
        p4_dir: p4.clone(),
        p3_dir: p3,
        ffx00_path: ffx00,
        boot1_path: boot1,
        auth: WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        },
        bundle_path,
        expected_stock_sha256: None,
        allow_p3_overlay_refresh: false,
    };

    let rep = execute_single_slot_update(&update_opts)
        .expect("single-slot update from unified InitramfsCpioZst must succeed");
    assert_eq!(
        rep.os_meta.rootfs_tar_sha256.as_deref(),
        Some(ir_sha.to_string().as_str())
    );
    let loaded = load_os_meta(&p4.join(OS_META_REL_PATH)).unwrap();
    assert_eq!(
        loaded.rootfs_tar_sha256.as_deref(),
        Some(ir_sha.to_string().as_str())
    );

    let rf = p4.join("mzd-boot/os/rootfs");
    let m1 = fs::symlink_metadata(rf.join("usr/lib/dri/etnaviv_dri.so")).unwrap();
    let m2 = fs::symlink_metadata(rf.join("usr/lib/dri/imx-drm_dri.so")).unwrap();
    assert_eq!(m1.ino(), m2.ino());
    assert_eq!(
        fs::read(rf.join("bin/mzd-guest")).unwrap(),
        b"GUEST_ELF_PAYLOAD"
    );
}

#[test]
fn single_frame_multifile_cpio_zst_emits_monotonic_mid_frame_progress() {
    let tmp = TempDir::new("midframe-progress");
    let mut cpio = Vec::new();
    push_newc(&mut cpio, 1, CPIO_MODE_DIR, 2, "usr/share/blobs", &[]);
    // Generate 6 files of 512 KiB (3 MiB total > 2 MiB wlog=21 zstd window) of pseudo-random
    // bytes so ruzstd's streaming window drains across multiple blocks and emits genuinely
    // increasing mid-frame compressed-byte progress ticks strictly inside (0, total).
    let mut state: u32 = 0x1357_9BDF;
    for idx in 0..6u32 {
        let mut payload = vec![0u8; 512 * 1024];
        for b in &mut payload {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *b = (state & 0xFF) as u8;
        }
        let name = format!("usr/share/blobs/chunk-{idx}.bin");
        push_newc(&mut cpio, 100 + idx, 0o100_644, 1, &name, &payload);
    }
    push_trailer(&mut cpio);

    let single_frame = try_compress_with_zstd_cli(&cpio)
        .unwrap_or_else(|| build_raw_zstd_frame(&cpio, Some(7 << 3)));
    let archive_path = tmp.path().join("single-frame.cpio.zst");
    fs::write(&archive_path, &single_frame).unwrap();
    let total = single_frame.len() as u64;

    for (label, mode) in [
        ("disabled", TarWritebackMode::Disabled),
        ("incremental", TarWritebackMode::Incremental),
    ] {
        let dst = tmp.path().join(format!("out-{label}"));
        let mut ticks = Vec::new();
        let rep =
            extract_cpio_zst_to_dir_with_writeback(&archive_path, &dst, None, mode, |done, tot| {
                ticks.push((done, tot))
            })
            .expect("single-frame multi-file extract must succeed");
        assert_eq!(rep.frame_count, 1);
        assert_eq!(rep.extracted_files, 6);
        assert_eq!(ticks.first().copied(), Some((0, total)));
        assert_eq!(ticks.last().copied(), Some((total, total)));
        assert!(
            ticks
                .windows(2)
                .all(|w| w[0].0 <= w[1].0 && w[0].1 == total),
            "{label}: progress must be monotonic: {ticks:?}"
        );
        let mut distinct_mid: Vec<u64> = ticks
            .iter()
            .map(|(d, _)| *d)
            .filter(|&d| d > 0 && d < total)
            .collect();
        distinct_mid.dedup();
        assert!(
            distinct_mid.len() >= 2,
            "{label}: expected >= 2 distinct mid-frame progress ticks in (0, {total}), got {ticks:?}"
        );
    }
}

#[test]
fn verify_cpio_zst_rejects_symlink_ancestor_and_path_kind_conflicts() {
    type ConflictEntry<'a> = (u32, u32, u32, &'a str, &'a [u8]);
    let tmp = TempDir::new("verify-conflicts");

    let cases: [(&str, Vec<ConflictEntry<'_>>); 8] = [
        (
            "symlink-ancestor",
            vec![
                (1, 0o120_777, 1, "foo", b"etc"),
                (2, 0o100_644, 1, "foo/passwd", b"x"),
            ],
        ),
        (
            "file-ancestor",
            vec![
                (1, 0o100_644, 1, "foo", b"regular"),
                (2, 0o100_644, 1, "foo/bar", b"x"),
            ],
        ),
        (
            "dir-over-file",
            vec![
                (1, 0o100_644, 1, "etc/item", b"regular"),
                (2, CPIO_MODE_DIR, 2, "etc/item", b""),
            ],
        ),
        (
            "dir-over-symlink",
            vec![
                (1, 0o120_777, 1, "etc/item", b"target"),
                (2, CPIO_MODE_DIR, 2, "etc/item", b""),
            ],
        ),
        (
            "file-over-dir",
            vec![
                (1, CPIO_MODE_DIR, 2, "etc/sub", b""),
                (2, 0o100_644, 1, "etc/sub", b"x"),
            ],
        ),
        (
            "symlink-over-dir",
            vec![
                (1, CPIO_MODE_DIR, 2, "etc/sub", b""),
                (2, 0o120_777, 1, "etc/sub", b"other"),
            ],
        ),
        (
            "benign-dev-through-symlink-parent",
            vec![
                (1, 0o120_777, 1, "dev", b"tmp"),
                // Encoded below with rdev=1:3 via RawNewc; sentinel mode 0o020_666 handled below
                (2, 0o020_666, 1, "dev/null", b""),
            ],
        ),
        (
            "hardlink-target-overwritten-by-symlink",
            vec![
                (10, 0o100_644, 2, "etc/hl-a", b""),
                (11, 0o120_777, 1, "etc/hl-a", b"other"),
                (10, 0o100_644, 2, "etc/hl-b", b"payload"),
            ],
        ),
    ];

    for (name, entries) in cases {
        let mut cpio = Vec::new();
        for (ino, mode, nlink, path, data) in entries {
            let (rmaj, rmin) = if mode == 0o020_666 { (1, 3) } else { (0, 0) };
            push_raw_newc_entry(
                &mut cpio,
                RawNewc {
                    ino,
                    mode,
                    nlink,
                    rdevmajor: rmaj,
                    rdevminor: rmin,
                    name: path,
                    data,
                },
            );
        }
        push_trailer(&mut cpio);
        let p = tmp.path().join(format!("{name}.cpio.zst"));
        fs::write(&p, build_raw_zstd_frame(&cpio, None)).unwrap();

        assert!(
            verify_cpio_zst_file(&p, None).is_err(),
            "verify_cpio_zst_file must reject `{name}`"
        );
        assert!(
            extract_cpio_zst_to_dir_with_writeback(
                &p,
                &tmp.path().join(format!("extract-{name}")),
                None,
                TarWritebackMode::Disabled,
                |_, _| {},
            )
            .is_err(),
            "extract_cpio_zst_to_dir_with_writeback must also reject `{name}`"
        );
    }
}
