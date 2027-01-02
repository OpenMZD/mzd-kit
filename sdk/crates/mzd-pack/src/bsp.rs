// SPDX-License-Identifier: GPL-3.0-or-later
//! Reproducible BSP artifact packers (`stage1`, `stage2-overlay`, `slot-initramfs`, and
//! `base-bundle`) plus shared CPIO stream parsing and firmware auditing helpers.

#![forbid(unsafe_code)]

use crate::archive::{
    MAX_BASE_TAR_BYTES, build_deterministic_tar, compress_gzip_deterministic, compress_lz4_legacy,
    compress_zstd, compress_zstd_wlog21, decompress_lz4_legacy_bounded, write_file_atomic,
};
use crate::{
    MAX_SLOT_INITRAMFS_BYTES, MAX_STAGE2_OVERLAY_BYTES, PackError, read_regular_no_symlink,
    sha256_bytes,
};
use goblin::elf::Elf;
use goblin::elf::header::{EM_ARM, ET_DYN, ET_EXEC};
use goblin::elf::program_header::PT_INTERP;
use mzd_boot_layout::mzd1::{
    MZD1_BACKEND_UBOOT, MZD1_HDR_LEN, MZD1_HDR_OFF, MZD1_MAGIC, MZD1_MAX_BYTES, MZD1_PREAMBLE_LEN,
    MZD1_STUB_OFF, MZD1_ZIMAGE_END_OFF, MZD1_ZIMAGE_START_OFF, Mzd1Header, parse_and_verify_mzd1,
    parse_and_verify_mzd1_with_max,
};
use option_a2_ffx00::cpio::{
    CPIO_CRC_MAGIC, CPIO_MODE_DIR, CPIO_MODE_REG_EXEC, CPIO_NEWC_MAGIC, CPIO_TRAILER_NAME,
    append_newc_entry,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const MAX_SLOT_RAW_BYTES: usize = 16 * 1024 * 1024;
const CPIO_MODE_SYMLINK: u32 = 0o120_777;

pub(crate) const WL128X_NVS: &str = "lib/firmware/ti-connectivity/wl128x-nvs.bin";
pub(crate) const WL128X_NVS_BYTES: usize = 1113;
pub(crate) const SLOT_INITRAMFS_REQUIRED_FW: &[&str] = &[
    WL128X_NVS,
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
];

pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub(crate) fn norm_rel_posix(raw: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

pub(crate) type CpioFileMap = BTreeMap<String, Vec<u8>>;
pub(crate) type CpioLinkMap = BTreeMap<String, String>;

pub(crate) fn index_cpio_entries(
    entries: Vec<OwnedCpioEntry>,
) -> Result<(CpioFileMap, CpioLinkMap), PackError> {
    let mut files = BTreeMap::new();
    let mut symlinks = BTreeMap::new();
    for e in entries {
        let Some(rel) = norm_rel_posix(&e.name) else {
            continue;
        };
        let ftype = e.mode & 0o170_000;
        if ftype == 0o100_000 {
            files.insert(rel.clone(), e.data);
            symlinks.remove(&rel);
        } else if ftype == 0o120_000 {
            let tgt = std::str::from_utf8(&e.data)
                .map_err(|_| PackError::Integrity(format!("non-UTF-8 CPIO symlink `{rel}`")))?
                .to_string();
            symlinks.insert(rel.clone(), tgt);
            files.remove(&rel);
        }
    }
    Ok((files, symlinks))
}

pub(crate) fn resolve_confined_link<'a, V: AsRef<[u8]>>(
    start: &str,
    prefix: &str,
    files: &'a BTreeMap<String, V>,
    symlinks: &BTreeMap<String, String>,
) -> Result<(String, &'a [u8]), String> {
    let mut cur = start.to_string();
    let mut seen = BTreeSet::new();
    for _ in 0..8 {
        if !prefix.is_empty() && !cur.starts_with(prefix) {
            return Err(format!("/{start} escapes /{prefix}"));
        }
        if let Some(blob) = files.get(&cur) {
            return Ok((cur, blob.as_ref()));
        }
        let Some(tgt) = symlinks.get(&cur) else {
            return if symlinks.contains_key(start) {
                Err(format!("/{start} is a dangling symlink"))
            } else {
                Err(format!("/{start} missing"))
            };
        };
        if !seen.insert(cur.clone()) {
            return Err(format!("/{start} symlink cycle"));
        }
        let joined = if tgt.starts_with('/') {
            tgt.clone()
        } else {
            let dir = cur.rsplit_once('/').map_or("", |(d, _)| d);
            format!("{dir}/{tgt}")
        };
        cur = norm_rel_posix(&joined).ok_or_else(|| format!("/{start} escapes root -> `{tgt}`"))?;
    }
    Err(format!("/{start} symlink chain > 8 hops"))
}

pub(crate) fn verify_required_firmware<V: AsRef<[u8]>>(
    files: &BTreeMap<String, V>,
    symlinks: &BTreeMap<String, String>,
    required: &[&str],
    label: &str,
) -> Result<(), PackError> {
    for &req in required {
        let (tgt, blob) = resolve_confined_link(req, "lib/firmware/", files, symlinks)
            .map_err(|e| PackError::Safety(format!("{label}: firmware check failed: {e}")))?;
        if blob.is_empty() {
            return Err(PackError::Safety(format!(
                "{label}: firmware /{req} resolved to empty /{tgt}"
            )));
        }
        if req == WL128X_NVS && blob.len() != WL128X_NVS_BYTES {
            return Err(PackError::Safety(format!(
                "{label}: /{req} resolved to /{tgt} ({} B, expected {WL128X_NVS_BYTES} B)",
                blob.len()
            )));
        }
    }
    Ok(())
}

/// Verify via `goblin` that `bytes` is a statically linked 32-bit LE ARM ELF executable/PIE
/// (`EM_ARM`, `0 PT_INTERP`, `0 DT_NEEDED`).
pub fn verify_static_arm32_elf(bytes: &[u8], label: &str) -> Result<(), PackError> {
    let elf = Elf::parse(bytes)
        .map_err(|e| PackError::Safety(format!("{label} is not a valid ELF binary: {e}")))?;
    if elf.is_64 || !elf.little_endian || elf.header.e_machine != EM_ARM {
        return Err(PackError::Safety(format!(
            "{label} must be 32-bit little-endian ARM ELF (e_machine={})",
            elf.header.e_machine
        )));
    }
    if elf.header.e_type != ET_EXEC && elf.header.e_type != ET_DYN {
        return Err(PackError::Safety(format!(
            "{label} must be ET_EXEC or ET_DYN (got e_type={})",
            elf.header.e_type
        )));
    }
    if elf.program_headers.iter().any(|ph| ph.p_type == PT_INTERP) {
        return Err(PackError::Safety(format!(
            "{label} has PT_INTERP (must be static ARMv7 binary)"
        )));
    }
    if !elf.libraries.is_empty() {
        return Err(PackError::Safety(format!(
            "{label} has DT_NEEDED entries {:?} (must be static ARMv7 binary)",
            elf.libraries
        )));
    }
    Ok(())
}

/// Summary returned after packing or verifying a Stage 1 `mzd-stage1.bin` image.
#[derive(Debug, Clone)]
pub struct Stage1Report {
    pub total_bytes: usize,
    pub header: Mzd1Header,
    pub sha256: String,
}

/// Summary returned after packing a BSP archive artifact.
#[derive(Debug, Clone)]
pub struct ArtifactReport {
    pub out_path: PathBuf,
    pub bytes: usize,
    pub raw_bytes: Option<usize>,
    pub sha256: String,
}

fn parse_semver_u16(raw: &str) -> Result<(u16, u16, u16), PackError> {
    let parts: Vec<&str> = raw.trim().split('.').collect();
    if parts.len() != 3 {
        return Err(PackError::Safety(format!(
            "invalid semver `{raw}` (expected MAJOR.MINOR.PATCH)"
        )));
    }
    let maj = parts[0]
        .parse::<u16>()
        .map_err(|_| PackError::Safety(format!("invalid semver major `{raw}`")))?;
    let min = parts[1]
        .parse::<u16>()
        .map_err(|_| PackError::Safety(format!("invalid semver minor `{raw}`")))?;
    let pat = parts[2]
        .parse::<u16>()
        .map_err(|_| PackError::Safety(format!("invalid semver patch `{raw}`")))?;
    Ok((maj, min, pat))
}

/// Options for packing a 512-byte ARM32 `stage1_stub.bin` + `u-boot.bin` into a verified `MZD1` image.
#[derive(Debug, Clone, Copy)]
pub struct Stage1PackOptions<'a> {
    pub stub_path: &'a Path,
    pub uboot_path: &'a Path,
    pub out_path: &'a Path,
    pub semver: &'a str,
    pub abi_ver: u16,
    pub caps: u32,
    pub max_bytes: usize,
    pub epoch_s: u64,
}

/// Pack a 512-byte ARM32 `stage1_stub.bin` + `u-boot.bin` into a verified `MZD1` `mzd-stage1.bin`.
pub fn pack_stage1_bin(opts: &Stage1PackOptions<'_>) -> Result<Stage1Report, PackError> {
    let (ver_maj, ver_min, ver_pat) = parse_semver_u16(opts.semver)?;
    let mut stub = read_regular_no_symlink(opts.stub_path, MZD1_PREAMBLE_LEN)?;
    if stub.len() != MZD1_PREAMBLE_LEN {
        return Err(PackError::Safety(format!(
            "stage1 preamble must be exactly {MZD1_PREAMBLE_LEN} bytes (got {})",
            stub.len()
        )));
    }
    let mut uboot = read_regular_no_symlink(opts.uboot_path, MZD1_MAX_BYTES)?;
    while !uboot.len().is_multiple_of(4) {
        uboot.push(0);
    }
    let total_len = MZD1_PREAMBLE_LEN + uboot.len();
    stub[MZD1_ZIMAGE_START_OFF..MZD1_ZIMAGE_START_OFF + 4].copy_from_slice(&0u32.to_le_bytes());
    stub[MZD1_ZIMAGE_END_OFF..MZD1_ZIMAGE_END_OFF + 4]
        .copy_from_slice(&(total_len as u32).to_le_bytes());

    let mut image = Vec::with_capacity(total_len);
    image.extend_from_slice(&stub);
    image.extend_from_slice(&uboot);

    let payload_crc = crc32fast::hash(&image[MZD1_STUB_OFF..]);
    let uboot_sha = sha256_bytes(&uboot).0;

    let mut hdr = [0u8; MZD1_HDR_LEN];
    hdr[0..4].copy_from_slice(&MZD1_MAGIC);
    hdr[4..6].copy_from_slice(&opts.abi_ver.to_le_bytes());
    hdr[6..8].copy_from_slice(&(MZD1_HDR_LEN as u16).to_le_bytes());
    hdr[8..10].copy_from_slice(&ver_maj.to_le_bytes());
    hdr[10..12].copy_from_slice(&ver_min.to_le_bytes());
    hdr[12..14].copy_from_slice(&ver_pat.to_le_bytes());
    hdr[14..16].copy_from_slice(&MZD1_BACKEND_UBOOT.to_le_bytes());
    hdr[16..20].copy_from_slice(&opts.caps.to_le_bytes());
    hdr[20..24].copy_from_slice(&(total_len as u32).to_le_bytes());
    hdr[24..28].copy_from_slice(&payload_crc.to_le_bytes());
    hdr[28..44].copy_from_slice(&uboot_sha[..16]);
    hdr[44..52].copy_from_slice(&opts.epoch_s.to_le_bytes());
    let hdr_crc = crc32fast::hash(&hdr[..60]);
    hdr[60..64].copy_from_slice(&hdr_crc.to_le_bytes());
    image[MZD1_HDR_OFF..MZD1_HDR_OFF + MZD1_HDR_LEN].copy_from_slice(&hdr);

    let verified = parse_and_verify_mzd1_with_max(&image, opts.max_bytes)
        .map_err(|e| PackError::Integrity(format!("packed mzd-stage1.bin invalid: {e}")))?;
    write_file_atomic(opts.out_path, &image, 0o644)?;
    Ok(Stage1Report {
        total_bytes: image.len(),
        header: verified,
        sha256: sha256_bytes(&image).to_hex(),
    })
}

/// Verify an existing packed `mzd-stage1.bin` file against MZD1 header/CRCs and `max_bytes`.
pub fn verify_stage1_bin(bin_path: &Path, max_bytes: usize) -> Result<Stage1Report, PackError> {
    let bytes = read_regular_no_symlink(bin_path, max_bytes)?;
    let verified = parse_and_verify_mzd1_with_max(&bytes, max_bytes)
        .map_err(|e| PackError::Integrity(format!("mzd-stage1.bin verification failed: {e}")))?;
    Ok(Stage1Report {
        total_bytes: bytes.len(),
        header: verified,
        sha256: sha256_bytes(&bytes).to_hex(),
    })
}

/// Pack deterministic Pure-Stock-3.0.35 Stage 2 overlay (`stage2-overlay.cpio.gz` or `.cpio`).
pub fn pack_stage2_overlay(
    option_a2_bin: &Path,
    carrier_bin: &Path,
    kexec_ko: &Path,
    out_path: &Path,
) -> Result<ArtifactReport, PackError> {
    let opt_a2 = read_regular_no_symlink(option_a2_bin, MAX_STAGE2_OVERLAY_BYTES)?;
    let carrier = read_regular_no_symlink(carrier_bin, MAX_STAGE2_OVERLAY_BYTES)?;
    let ko = read_regular_no_symlink(kexec_ko, 2 * 1024 * 1024)?;
    if opt_a2.is_empty() || carrier.is_empty() || ko.is_empty() {
        return Err(PackError::Safety(
            "stage2-overlay inputs must be non-empty regular files".to_string(),
        ));
    }
    verify_static_arm32_elf(&opt_a2, "option-a2-ffx00 (/mzd-boot)")?;
    verify_static_arm32_elf(&carrier, "mzd-carrier (/bin/mzd-carrier)")?;
    if ko.len() < 52 || &ko[..4] != b"\x7fELF" {
        return Err(PackError::Safety(
            "oc_kexec_jump.ko is not an ELF object".to_string(),
        ));
    }
    if !contains_bytes(&ko, b"glkx_abi=v2_cached") || !contains_bytes(&ko, b"glkx_stock_pid1=1") {
        return Err(PackError::Safety(
            "oc_kexec_jump.ko missing required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers"
                .to_string(),
        ));
    }

    let mut cpio = Vec::new();
    let entries: &[(&str, u32, u32, &[u8])] = &[
        ("bin", CPIO_MODE_DIR, 2, &[]),
        ("bin/mzd-carrier", CPIO_MODE_REG_EXEC, 1, &carrier),
        ("lib", CPIO_MODE_DIR, 2, &[]),
        ("lib/mzd-boot", CPIO_MODE_DIR, 2, &[]),
        ("lib/mzd-boot/oc_kexec_jump.ko", 0o100_644, 1, &ko),
        ("mzd-boot", CPIO_MODE_REG_EXEC, 1, &opt_a2),
    ];
    for (idx, &(name, mode, nlink, data)) in entries.iter().enumerate() {
        append_newc_entry(&mut cpio, (idx + 1) as u32, mode, nlink, name, data)
            .map_err(|e| PackError::Safety(format!("stage2 CPIO build failed: {e}")))?;
    }
    append_newc_entry(&mut cpio, 0, 0, 1, CPIO_TRAILER_NAME, &[])
        .map_err(|e| PackError::Safety(format!("stage2 CPIO trailer failed: {e}")))?;

    let final_bytes = if out_path.to_string_lossy().ends_with(".cpio") {
        cpio.clone()
    } else {
        compress_gzip_deterministic(&cpio)?
    };
    if final_bytes.len() > MAX_STAGE2_OVERLAY_BYTES {
        return Err(PackError::Safety(format!(
            "stage2-overlay ({} B) exceeds {MAX_STAGE2_OVERLAY_BYTES} B cap",
            final_bytes.len()
        )));
    }
    write_file_atomic(out_path, &final_bytes, 0o644)?;
    Ok(ArtifactReport {
        out_path: out_path.to_path_buf(),
        bytes: final_bytes.len(),
        raw_bytes: Some(cpio.len()),
        sha256: sha256_bytes(&final_bytes).to_hex(),
    })
}

/// Options for packing a minimal Stage 1 `slot-initramfs.cpio.{lz4,zst,gz,}`.
#[derive(Debug, Clone)]
pub struct SlotInitramfsOptions {
    pub base_initramfs: Option<PathBuf>,
    pub firmware_dir: Option<PathBuf>,
    pub slot_init: PathBuf,
    pub out_path: PathBuf,
}

/// USB Wi-Fi dongle firmware (~12 MiB) stays out of the Stage 1 `slot-initramfs`; dongle drivers load
/// it from the mounted OS rootfs. `rel` is relative to `/lib/firmware`.
pub fn is_usb_wifi_firmware(rel: &str) -> bool {
    ["rtw88/", "rtw89/", "mediatek/", "mt7662", "LICENCE."]
        .iter()
        .any(|p| rel.starts_with(p))
}

/// Owned entry extracted from an uncompressed or multi-frame SVR4 `newc`/`crc` CPIO stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedCpioEntry {
    pub name: String,
    pub mode: u32,
    pub data: Vec<u8>,
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn parse_one_newc_archive_exact(
    archive: &[u8],
    start: usize,
    out: &mut Vec<OwnedCpioEntry>,
) -> Result<usize, PackError> {
    let mut pos = start;
    while pos < archive.len() {
        let hdr_end = pos
            .checked_add(110)
            .ok_or_else(|| PackError::Integrity("CPIO header offset overflow".to_string()))?;
        if hdr_end > archive.len() {
            return Err(PackError::Integrity(
                "truncated SVR4 newc CPIO header".to_string(),
            ));
        }
        let magic = &archive[pos..pos + 6];
        if magic != CPIO_NEWC_MAGIC && magic != CPIO_CRC_MAGIC {
            return Err(PackError::Integrity(format!(
                "invalid SVR4 newc CPIO magic at offset {pos}: {:02x?}",
                magic
            )));
        }
        let parse_hex = |off: usize| -> Result<u32, PackError> {
            let s = std::str::from_utf8(&archive[pos + off..pos + off + 8]).map_err(|_| {
                PackError::Integrity(format!("non-ASCII CPIO header field at {pos}+{off}"))
            })?;
            u32::from_str_radix(s, 16)
                .map_err(|_| PackError::Integrity(format!("invalid hex CPIO header `{s}`")))
        };
        let mode = parse_hex(14)?;
        let filesize = parse_hex(54)? as usize;
        let namesize = parse_hex(94)? as usize;
        if namesize == 0 {
            return Err(PackError::Integrity(
                "CPIO entry has zero namesize".to_string(),
            ));
        }
        let name_end = hdr_end
            .checked_add(namesize)
            .ok_or_else(|| PackError::Integrity("CPIO namesize overflow".to_string()))?;
        if name_end > archive.len() {
            return Err(PackError::Integrity(
                "CPIO entry name extends past archive EOF".to_string(),
            ));
        }
        let raw_name = &archive[hdr_end..name_end];
        let trimmed = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
        let name = std::str::from_utf8(trimmed)
            .map_err(|_| PackError::Integrity("non-UTF-8 CPIO entry name".to_string()))?
            .to_string();
        let data_start = align4(name_end);
        let data_end = data_start
            .checked_add(filesize)
            .ok_or_else(|| PackError::Integrity("CPIO filesize overflow".to_string()))?;
        if data_end > archive.len() {
            return Err(PackError::Integrity(format!(
                "CPIO entry `{name}` data extends past archive EOF"
            )));
        }
        if name == CPIO_TRAILER_NAME {
            return Ok(align4(data_end));
        }
        out.push(OwnedCpioEntry {
            name,
            mode,
            data: archive[data_start..data_end].to_vec(),
        });
        pos = align4(data_end);
    }
    Err(PackError::Integrity(
        "CPIO archive missing TRAILER!!!".to_string(),
    ))
}

/// Parse an entire uncompressed SVR4 `newc`/`crc` CPIO stream including NUL-padded concatenated
/// archives, walking exact 110-byte headers and failing closed on non-zero trailing garbage.
pub fn parse_all_newc_entries(stream: &[u8]) -> Result<Vec<OwnedCpioEntry>, PackError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < stream.len() && stream[pos] == 0 {
        pos += 1;
    }
    if pos >= stream.len() {
        return Err(PackError::Integrity("empty CPIO stream".to_string()));
    }
    loop {
        pos = parse_one_newc_archive_exact(stream, pos, &mut out)?;
        while pos < stream.len() && stream[pos] == 0 {
            pos += 1;
        }
        if pos >= stream.len() {
            return Ok(out);
        }
    }
}

/// Decode a single- or multi-frame Linux initramfs stream (Zstd, gzip, LZ4-legacy, or raw SVR4
/// `newc`/`crc` CPIO, with optional NUL padding between frames) into exact parsed CPIO entries.
/// Fails closed on XZ (when `forbid_xz` is true), size cap overflow, or non-zero trailing garbage.
pub fn decode_initramfs_stream(
    raw: &[u8],
    max_bytes: usize,
    forbid_xz: bool,
) -> Result<Vec<OwnedCpioEntry>, PackError> {
    const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut total_uncompressed = 0usize;
    let mut frames = 0usize;
    while pos < raw.len() {
        while pos < raw.len() && raw[pos] == 0 {
            pos += 1;
        }
        if pos >= raw.len() {
            break;
        }
        let rem = &raw[pos..];
        let budget = max_bytes.saturating_sub(total_uncompressed);
        if rem.starts_with(CPIO_NEWC_MAGIC) || rem.starts_with(CPIO_CRC_MAGIC) {
            let next = parse_one_newc_archive_exact(raw, pos, &mut out)?;
            total_uncompressed = total_uncompressed.saturating_add(next - pos);
            pos = next;
        } else if rem.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
            let mut dec = zstd::stream::read::Decoder::with_buffer(Cursor::new(rem))
                .map_err(|e| PackError::Integrity(format!("zstd frame init failed: {e}")))?
                .single_frame();
            let mut buf = Vec::new();
            dec.by_ref()
                .take((budget + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|e| PackError::Integrity(format!("zstd frame decode failed: {e}")))?;
            if buf.len() > budget {
                return Err(PackError::Integrity(format!(
                    "initramfs decompressed payload exceeds {max_bytes} B cap"
                )));
            }
            let consumed = dec.finish().position() as usize;
            if consumed == 0 {
                return Err(PackError::Integrity("zero-length zstd frame".to_string()));
            }
            total_uncompressed = total_uncompressed.saturating_add(buf.len());
            out.extend(parse_all_newc_entries(&buf)?);
            pos += consumed;
        } else if rem.starts_with(&[0x1F, 0x8B]) {
            let mut dec = flate2::bufread::GzDecoder::new(Cursor::new(rem));
            let mut buf = Vec::new();
            dec.by_ref()
                .take((budget + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|e| PackError::Integrity(format!("gzip frame decode failed: {e}")))?;
            if buf.len() > budget {
                return Err(PackError::Integrity(format!(
                    "initramfs decompressed payload exceeds {max_bytes} B cap"
                )));
            }
            let consumed = dec.into_inner().position() as usize;
            if consumed == 0 {
                return Err(PackError::Integrity("zero-length gzip frame".to_string()));
            }
            total_uncompressed = total_uncompressed.saturating_add(buf.len());
            out.extend(parse_all_newc_entries(&buf)?);
            pos += consumed;
        } else if rem.starts_with(&crate::archive::LZ4_LEGACY_MAGIC) {
            let (buf, consumed) = decompress_lz4_legacy_bounded(rem, budget)?;
            total_uncompressed = total_uncompressed.saturating_add(buf.len());
            out.extend(parse_all_newc_entries(&buf)?);
            pos += consumed;
        } else if rem.starts_with(XZ_MAGIC) {
            return Err(PackError::Integrity(if forbid_xz {
                "xz initramfs frame is unsupported by Stage 1".to_string()
            } else {
                "xz initramfs frame is unsupported by mzd-pack verifier".to_string()
            }));
        } else {
            return Err(PackError::Integrity(format!(
                "unrecognized initramfs frame or trailing garbage at offset {pos}"
            )));
        }
        frames += 1;
    }
    if frames == 0 {
        return Err(PackError::Integrity("empty initramfs stream".to_string()));
    }
    Ok(out)
}

fn load_slot_base_firmware(
    path: &Path,
    files: &mut CpioFileMap,
    symlinks: &mut CpioLinkMap,
) -> Result<(), PackError> {
    let raw = read_regular_no_symlink(path, MAX_BASE_TAR_BYTES)?;
    let entries = decode_initramfs_stream(&raw, MAX_BASE_TAR_BYTES, false)?;
    let (base_files, base_links) = index_cpio_entries(entries)?;
    for (rel, data) in base_files {
        if rel.starts_with("lib/firmware/") {
            files.insert(rel.clone(), data);
            symlinks.remove(&rel);
        }
    }
    for (rel, tgt) in base_links {
        if rel.starts_with("lib/firmware/") {
            symlinks.insert(rel.clone(), tgt);
            files.remove(&rel);
        }
    }
    Ok(())
}

fn stage_slot_firmware_dir(
    fw_dir: &Path,
    files: &mut CpioFileMap,
    symlinks: &mut CpioLinkMap,
) -> Result<(), PackError> {
    let meta = fs::symlink_metadata(fw_dir)
        .map_err(|e| PackError::Io(format!("stat {}: {e}", fw_dir.display())))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(PackError::Safety(format!(
            "--firmware-dir must be a non-symlink directory: {}",
            fw_dir.display()
        )));
    }
    for ent in WalkDir::new(fw_dir).follow_links(false).sort_by_file_name() {
        let ent = ent.map_err(|e| PackError::Io(format!("walk firmware: {e}")))?;
        if ent.path() == fw_dir || ent.file_type().is_dir() {
            continue;
        }
        let rel_sub = ent
            .path()
            .strip_prefix(fw_dir)
            .map_err(|e| PackError::Io(format!("strip_prefix: {e}")))?
            .to_str()
            .ok_or_else(|| PackError::Safety("non-UTF-8 firmware path".to_string()))?
            .replace('\\', "/");
        let Some(rel) = norm_rel_posix(&format!("lib/firmware/{rel_sub}")) else {
            continue;
        };
        if ent.file_type().is_symlink() {
            let tgt = fs::read_link(ent.path())
                .map_err(|e| PackError::Io(format!("readlink {}: {e}", ent.path().display())))?;
            let tgt_str = tgt
                .to_str()
                .ok_or_else(|| PackError::Safety("non-UTF-8 firmware symlink".to_string()))?
                .to_string();
            symlinks.insert(rel.clone(), tgt_str);
            files.remove(&rel);
        } else if ent.file_type().is_file() {
            let data = fs::read(ent.path())
                .map_err(|e| PackError::Io(format!("read {}: {e}", ent.path().display())))?;
            files.insert(rel.clone(), data);
            symlinks.remove(&rel);
        }
    }
    Ok(())
}

fn finalize_and_audit_slot_firmware(
    files: &CpioFileMap,
    symlinks: &mut CpioLinkMap,
) -> Result<(), PackError> {
    let has = |k: &str, s: &CpioLinkMap| files.contains_key(k) || s.contains_key(k);
    if has("lib/firmware/vpu_fw_imx6q.bin", symlinks)
        && !has("lib/firmware/v4l-coda960-imx6q.bin", symlinks)
    {
        symlinks.insert(
            "lib/firmware/v4l-coda960-imx6q.bin".to_string(),
            "vpu_fw_imx6q.bin".to_string(),
        );
    } else if has("lib/firmware/v4l-coda960-imx6q.bin", symlinks)
        && !has("lib/firmware/vpu_fw_imx6q.bin", symlinks)
    {
        symlinks.insert(
            "lib/firmware/vpu_fw_imx6q.bin".to_string(),
            "v4l-coda960-imx6q.bin".to_string(),
        );
    }
    if has("lib/firmware/vpu_fw_imx6q.bin", symlinks)
        && !has("lib/firmware/vpu/vpu_fw_imx6q.bin", symlinks)
    {
        symlinks.insert(
            "lib/firmware/vpu/vpu_fw_imx6q.bin".to_string(),
            "../vpu_fw_imx6q.bin".to_string(),
        );
    }
    if has("lib/firmware/ti-connectivity/TI128x_INIT.bts", symlinks)
        && !has("lib/firmware/ti-connectivity/TIInit_10.6.15.bts", symlinks)
    {
        symlinks.insert(
            "lib/firmware/ti-connectivity/TIInit_10.6.15.bts".to_string(),
            "TI128x_INIT.bts".to_string(),
        );
    }
    for (rel, tgt) in symlinks.iter() {
        let joined = if tgt.starts_with('/') {
            tgt.clone()
        } else {
            let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
            format!("{dir}/{tgt}")
        };
        let Some(next) = norm_rel_posix(&joined) else {
            return Err(PackError::Safety(format!(
                "slot-initramfs firmware symlink escapes root: {rel} -> {tgt}"
            )));
        };
        if !next.starts_with("lib/firmware/") {
            return Err(PackError::Safety(format!(
                "slot-initramfs firmware symlink escapes lib/firmware/: {rel} -> {tgt}"
            )));
        }
    }
    verify_required_firmware(
        files,
        symlinks,
        SLOT_INITRAMFS_REQUIRED_FW,
        "slot-initramfs",
    )
}

fn emit_slot_cpio_and_compress(
    files: &CpioFileMap,
    symlinks: &CpioLinkMap,
    out_path: &Path,
) -> Result<ArtifactReport, PackError> {
    let mut dirs: BTreeSet<String> = [
        "bin",
        "dev",
        "lib",
        "lib/firmware",
        "mnt",
        "newroot",
        "proc",
        "run",
        "sbin",
        "sys",
        "tmp",
        "var",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for rel in files.keys().chain(symlinks.keys()) {
        let mut cur = rel.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            dirs.insert(parent.to_string());
            cur = parent;
        }
    }

    let mut cpio = Vec::new();
    let mut ino = 1u32;
    for d in &dirs {
        append_newc_entry(&mut cpio, ino, CPIO_MODE_DIR, 2, d, &[])
            .map_err(|e| PackError::Safety(format!("slot CPIO dir `{d}`: {e}")))?;
        ino += 1;
    }
    let all_paths: BTreeSet<&String> = files.keys().chain(symlinks.keys()).collect();
    for rel in all_paths {
        if let Some(blob) = files.get(rel) {
            let mode = if rel == "init" {
                CPIO_MODE_REG_EXEC
            } else {
                0o100_644
            };
            append_newc_entry(&mut cpio, ino, mode, 1, rel, blob)
                .map_err(|e| PackError::Safety(format!("slot CPIO file `{rel}`: {e}")))?;
        } else if let Some(tgt) = symlinks.get(rel) {
            append_newc_entry(&mut cpio, ino, CPIO_MODE_SYMLINK, 1, rel, tgt.as_bytes())
                .map_err(|e| PackError::Safety(format!("slot CPIO symlink `{rel}`: {e}")))?;
        }
        ino += 1;
    }
    append_newc_entry(&mut cpio, 0, 0, 1, CPIO_TRAILER_NAME, &[])
        .map_err(|e| PackError::Safety(format!("slot CPIO trailer: {e}")))?;
    if cpio.len() > MAX_SLOT_RAW_BYTES {
        return Err(PackError::Safety(format!(
            "raw slot-initramfs ({} B) exceeds {MAX_SLOT_RAW_BYTES} B cap",
            cpio.len()
        )));
    }
    let out_str = out_path.to_string_lossy();
    let final_bytes = if out_str.ends_with(".cpio.lz4") {
        compress_lz4_legacy(&cpio)
    } else if out_str.ends_with(".cpio.gz") {
        compress_gzip_deterministic(&cpio)?
    } else if out_str.ends_with(".cpio") {
        cpio.clone()
    } else {
        compress_zstd_wlog21(&cpio)?
    };
    if final_bytes.len() > MAX_SLOT_INITRAMFS_BYTES {
        return Err(PackError::Safety(format!(
            "slot-initramfs ({} B) exceeds {MAX_SLOT_INITRAMFS_BYTES} B cap",
            final_bytes.len()
        )));
    }
    write_file_atomic(out_path, &final_bytes, 0o644)?;
    Ok(ArtifactReport {
        out_path: out_path.to_path_buf(),
        bytes: final_bytes.len(),
        raw_bytes: Some(cpio.len()),
        sha256: sha256_bytes(&final_bytes).to_hex(),
    })
}

/// Pack deterministic minimal Stage 1 `slot-initramfs.cpio.{lz4,zst,gz,}` for fast `switch_root`.
pub fn pack_slot_initramfs(opts: &SlotInitramfsOptions) -> Result<ArtifactReport, PackError> {
    let init_bytes = read_regular_no_symlink(&opts.slot_init, MAX_SLOT_RAW_BYTES)?;
    if init_bytes.is_empty() {
        return Err(PackError::Safety("slot-init is empty".to_string()));
    }
    verify_static_arm32_elf(&init_bytes, "init")?;
    if opts.base_initramfs.is_none() && opts.firmware_dir.is_none() {
        return Err(PackError::Safety(
            "slot-initramfs requires --base-initramfs or --firmware-dir".to_string(),
        ));
    }

    let mut files = CpioFileMap::new();
    let mut symlinks = CpioLinkMap::new();
    if let Some(ref base) = opts.base_initramfs {
        load_slot_base_firmware(base, &mut files, &mut symlinks)?;
    }
    if let Some(ref fw_dir) = opts.firmware_dir {
        stage_slot_firmware_dir(fw_dir, &mut files, &mut symlinks)?;
    }
    let is_excluded_fw = |k: &str| {
        matches!(
            k,
            "lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin"
                | "lib/firmware/ti-connectivity/wl128x-fw-5-mr.bin"
        ) || k
            .strip_prefix("lib/firmware/")
            .is_some_and(is_usb_wifi_firmware)
    };
    files.retain(|k, _| !is_excluded_fw(k));
    symlinks.retain(|k, _| !is_excluded_fw(k));
    files.insert("init".to_string(), init_bytes);

    finalize_and_audit_slot_firmware(&files, &mut symlinks)?;
    emit_slot_cpio_and_compress(&files, &symlinks, &opts.out_path)
}

/// Normalized tar path inside `mzd-kit-base-<ver>.tar.*` for the static ARMv7 musl
/// `mzd-bootstrap` binary.
pub const BOOTSTRAP_BIN_TAR_PATH: &str = "bootstrap/mzd-bootstrap";

/// Options for packing a reproducible `mzd-kit-base-<ver>.tar.{zst,gz,}` bundle.
#[derive(Debug, Clone)]
pub struct BaseBundleOptions {
    pub kit_version: String,
    pub profile: String,
    pub zimage: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: PathBuf,
    pub kexec_ko: Option<PathBuf>,
    pub stage1_bin: Option<PathBuf>,
    pub stage2_overlay: Option<PathBuf>,
    pub slot_initramfs: Option<PathBuf>,
    pub bootstrap_bin: Option<PathBuf>,
    pub proprietary_firmware_included: bool,
    pub out_bundle: PathBuf,
}

#[derive(Serialize)]
struct BaseComponentJson {
    bytes: usize,
    path: String,
    sha256: String,
}

#[derive(Serialize)]
struct BaseManifestJson<'a> {
    arch: &'a str,
    board: &'a str,
    components: BTreeMap<String, BaseComponentJson>,
    guest_persist_root: &'a str,
    kexec_initrd_addr: &'a str,
    kit_version: &'a str,
    profile: &'a str,
    proprietary_firmware_included: bool,
    runtime_dir: &'a str,
    schema_version: u32,
}

fn file_basename(path: &Path) -> Result<String, PackError> {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(String::from)
        .ok_or_else(|| PackError::Safety(format!("invalid filename: {}", path.display())))
}

fn add_base_component(
    key: &str,
    rel: String,
    src: &Path,
    max_sz: usize,
    components: &mut BTreeMap<String, BaseComponentJson>,
    raw_entries: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), PackError> {
    let data = read_regular_no_symlink(src, max_sz)?;
    if data.is_empty() {
        return Err(PackError::Safety(format!(
            "base bundle component `{key}` is empty: {}",
            src.display()
        )));
    }
    if key == "stage1_bin" {
        parse_and_verify_mzd1(&data).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
    } else if key == "bootstrap_bin" {
        verify_static_arm32_elf(&data, BOOTSTRAP_BIN_TAR_PATH)?;
    }
    components.insert(
        key.to_string(),
        BaseComponentJson {
            bytes: data.len(),
            path: rel.clone(),
            sha256: sha256_bytes(&data).to_hex(),
        },
    );
    raw_entries.insert(rel, data);
    Ok(())
}

fn write_base_bundle_archive(
    opts: &BaseBundleOptions,
    components: BTreeMap<String, BaseComponentJson>,
    mut raw_entries: BTreeMap<String, Vec<u8>>,
) -> Result<ArtifactReport, PackError> {
    let manifest = BaseManifestJson {
        arch: "armv7-unknown-linux-gnueabihf",
        board: "mazda-gen1",
        components,
        guest_persist_root: "/var/lib/mzd/guest",
        kexec_initrd_addr: "0x1C000000",
        kit_version: &opts.kit_version,
        profile: &opts.profile,
        proprietary_firmware_included: opts.proprietary_firmware_included,
        runtime_dir: "/run/mzd",
        schema_version: 1,
    };
    let mut manifest_text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| PackError::Io(format!("serialize manifest.json: {e}")))?;
    manifest_text.push('\n');
    raw_entries.insert("manifest.json".to_string(), manifest_text.into_bytes());

    let mut sums = String::new();
    for (rel, data) in &raw_entries {
        sums.push_str(&format!("{}  {rel}\n", sha256_bytes(data).to_hex()));
    }
    raw_entries.insert("SHA256SUMS".to_string(), sums.into_bytes());

    let prefix = format!("mzd-kit-base-{}", opts.kit_version);
    let tar_inputs: Vec<(String, u32, &[u8])> = raw_entries
        .iter()
        .map(|(rel, data)| {
            let mode = if rel == BOOTSTRAP_BIN_TAR_PATH {
                0o755u32
            } else {
                0o644u32
            };
            (format!("{prefix}/{rel}"), mode, data.as_slice())
        })
        .collect();
    let tar_bytes = build_deterministic_tar(&tar_inputs)?;

    let out_str = opts.out_bundle.to_string_lossy();
    let final_bytes = if out_str.ends_with(".tar.zst") {
        compress_zstd(&tar_bytes, 19, None)?
    } else if out_str.ends_with(".tar.gz") {
        compress_gzip_deterministic(&tar_bytes)?
    } else if out_str.ends_with(".tar") {
        tar_bytes
    } else {
        return Err(PackError::Safety(format!(
            "--out must end with .tar.zst, .tar.gz, or .tar: {}",
            opts.out_bundle.display()
        )));
    };
    write_file_atomic(&opts.out_bundle, &final_bytes, 0o644)?;
    Ok(ArtifactReport {
        out_path: opts.out_bundle.clone(),
        bytes: final_bytes.len(),
        raw_bytes: None,
        sha256: sha256_bytes(&final_bytes).to_hex(),
    })
}

/// Pack a reproducible `mzd-kit-base-<ver>.tar.{zst,gz,}` bundle with `manifest.json` + `SHA256SUMS`.
pub fn pack_base_bundle(opts: &BaseBundleOptions) -> Result<ArtifactReport, PackError> {
    if opts.kit_version.is_empty()
        || !opts
            .kit_version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return Err(PackError::Safety(format!(
            "invalid --kit-version `{}`",
            opts.kit_version
        )));
    }
    if opts.profile != "sd-only" && opts.profile != "fastboot-emmc-boot1" {
        return Err(PackError::Safety(format!(
            "invalid --profile `{}` (expected sd-only or fastboot-emmc-boot1)",
            opts.profile
        )));
    }
    if opts.stage1_bin.is_some() != opts.stage2_overlay.is_some() {
        return Err(PackError::Safety(
            "--stage1-bin and --stage2-overlay must be supplied together".to_string(),
        ));
    }

    let mut components = BTreeMap::new();
    let mut raw_entries = BTreeMap::new();
    add_base_component(
        "zimage",
        "zImage".to_string(),
        &opts.zimage,
        64 * 1024 * 1024,
        &mut components,
        &mut raw_entries,
    )?;
    add_base_component(
        "dtb",
        format!("dtb/{}", file_basename(&opts.dtb)?),
        &opts.dtb,
        2 * 1024 * 1024,
        &mut components,
        &mut raw_entries,
    )?;
    add_base_component(
        "initramfs",
        format!("initramfs/{}", file_basename(&opts.initramfs)?),
        &opts.initramfs,
        MAX_BASE_TAR_BYTES,
        &mut components,
        &mut raw_entries,
    )?;
    if let Some(ref ko) = opts.kexec_ko {
        add_base_component(
            "kexec_ko",
            format!("kexec/{}", file_basename(ko)?),
            ko,
            16 * 1024 * 1024,
            &mut components,
            &mut raw_entries,
        )?;
    }
    if let Some(ref s1) = opts.stage1_bin {
        add_base_component(
            "stage1_bin",
            "stage1/mzd-stage1.bin".to_string(),
            s1,
            MZD1_MAX_BYTES,
            &mut components,
            &mut raw_entries,
        )?;
    }
    if let Some(ref s2) = opts.stage2_overlay {
        let ov_name = if s2.to_string_lossy().ends_with(".gz") {
            "stage2-overlay.cpio.gz"
        } else {
            "stage2-overlay.cpio"
        };
        add_base_component(
            "stage2_overlay",
            format!("stage2/{ov_name}"),
            s2,
            MAX_STAGE2_OVERLAY_BYTES,
            &mut components,
            &mut raw_entries,
        )?;
    }
    if let Some(ref si) = opts.slot_initramfs {
        add_base_component(
            "slot_initramfs",
            format!("stage2/{}", file_basename(si)?),
            si,
            MAX_SLOT_INITRAMFS_BYTES,
            &mut components,
            &mut raw_entries,
        )?;
    }
    if let Some(ref bs) = opts.bootstrap_bin {
        add_base_component(
            "bootstrap_bin",
            BOOTSTRAP_BIN_TAR_PATH.to_string(),
            bs,
            16 * 1024 * 1024,
            &mut components,
            &mut raw_entries,
        )?;
    }
    write_base_bundle_archive(opts, components, raw_entries)
}
