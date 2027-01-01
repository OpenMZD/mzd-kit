// SPDX-License-Identifier: GPL-3.0-or-later
//! Inner archive and ELF verifiers for `mzd-pack verify --strict-consumer`:
//! - `stage2-overlay.cpio.gz`: valid gzip+CPIO, static ARM32 `/mzd-boot` + `/bin/mzd-carrier`,
//!   and `/lib/mzd-boot/oc_kexec_jump.ko`.
//! - `slot-initramfs`: valid non-XZ stream, static ARM32 `/init`, and required early-probe
//!   firmware (including exact 1,113-byte `wl128x-nvs.bin`).
//! - Guest `initramfs`: valid multi-frame stream, WL128x radio NVS/firmware sanity, Mesa
//!   `shader_cache=enabled` profile, vaulted `cprxd.toml`, and `cprxd` BlueZ D-Bus non-lobotomy.

#![forbid(unsafe_code)]

use crate::PackError;
use crate::archive::decompress_gzip_bounded;
use crate::bsp::{
    OwnedCpioEntry, decode_initramfs_stream, parse_all_newc_entries, verify_static_arm32_elf,
};
use goblin::elf::Elf;
use goblin::elf::header::{EM_ARM, ET_REL};
use option_a2_ffx00::cpio::{CPIO_CRC_MAGIC, CPIO_NEWC_MAGIC};
use std::collections::{BTreeMap, BTreeSet};

const MAX_DECOMPRESSED_BYTES: usize = 512 * 1024 * 1024;
const WL128X_NVS: &str = "lib/firmware/ti-connectivity/wl128x-nvs.bin";
const WL128X_FW_MR: &str = "lib/firmware/ti-connectivity/wl128x-fw-5-mr.bin";
const WL128X_FW_SR: &str = "lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin";
const WL128X_NVS_BYTES: usize = 1113;

const SLOT_INITRAMFS_REQUIRED_FW: &[&str] = &[
    WL128X_NVS,
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
];

const CPRXD_CANONICAL_PATHS: &[&str] = &[
    "usr/bin/cprxd",
    "bin/cprxd",
    "usr/local/bin/cprxd",
    "usr/sbin/cprxd",
    "sbin/cprxd",
];

const MESA_PROFILE_PATHS: &[&str] = &[
    "usr/share/mzd/mesa-profile.txt",
    "usr/share/greenlight/mesa-profile.txt",
];

const CPRXD_MANIFEST_PATH: &str = "etc/mzd/services.d/cprxd.toml";
const RETIRED_CPRXD_SH_PATH: &str = "etc/mzd/services.d/cprxd.sh";

fn norm_rel(raw: &str) -> Option<String> {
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

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

type CpioFileMap = BTreeMap<String, Vec<u8>>;
type CpioLinkMap = BTreeMap<String, String>;

fn index_cpio_entries(
    entries: Vec<OwnedCpioEntry>,
) -> Result<(CpioFileMap, CpioLinkMap), PackError> {
    let mut files = BTreeMap::new();
    let mut symlinks = BTreeMap::new();
    for e in entries {
        let Some(rel) = norm_rel(&e.name) else {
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

fn resolve_confined_link<'a>(
    start: &str,
    prefix: &str,
    files: &'a BTreeMap<String, Vec<u8>>,
    symlinks: &BTreeMap<String, String>,
) -> Result<(String, &'a [u8]), String> {
    let mut cur = start.to_string();
    let mut seen = BTreeSet::new();
    for _ in 0..8 {
        if !prefix.is_empty() && !cur.starts_with(prefix) {
            return Err(format!("/{start} escapes /{prefix}"));
        }
        if let Some(blob) = files.get(&cur) {
            return Ok((cur, blob.as_slice()));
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
        cur = norm_rel(&joined).ok_or_else(|| format!("/{start} escapes root -> `{tgt}`"))?;
    }
    Err(format!("/{start} symlink chain > 8 hops"))
}

fn verify_required_firmware(
    files: &BTreeMap<String, Vec<u8>>,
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

/// Strictly verify `stage2-overlay.cpio.gz` (or raw CPIO): valid archive, static ARM32
/// `/mzd-boot` + `/bin/mzd-carrier`, and ARM32 relocatable `/lib/mzd-boot/oc_kexec_jump.ko`.
pub fn verify_stage2_overlay_strict(ov_bytes: &[u8]) -> Result<(), PackError> {
    let cpio_buf;
    let cpio: &[u8] = if ov_bytes.starts_with(&[0x1F, 0x8B]) {
        cpio_buf = decompress_gzip_bounded(ov_bytes, MAX_DECOMPRESSED_BYTES)?;
        &cpio_buf
    } else if ov_bytes.starts_with(CPIO_NEWC_MAGIC) || ov_bytes.starts_with(CPIO_CRC_MAGIC) {
        ov_bytes
    } else {
        return Err(PackError::Integrity(
            "stage2_overlay must be gzip or SVR4 newc CPIO".to_string(),
        ));
    };

    let entries = parse_all_newc_entries(cpio)?;
    let (files, symlinks) = index_cpio_entries(entries)?;

    if symlinks.contains_key("mzd-boot") {
        return Err(PackError::Safety(
            "stage2_overlay:/mzd-boot must be a regular static ARM32 ELF, not a symlink"
                .to_string(),
        ));
    }
    let mzd_boot = files.get("mzd-boot").ok_or_else(|| {
        PackError::Safety("stage2_overlay missing required /mzd-boot PID-1 binary".to_string())
    })?;
    verify_static_arm32_elf(mzd_boot, "stage2_overlay:/mzd-boot")?;

    if symlinks.contains_key("bin/mzd-carrier") {
        return Err(PackError::Safety(
            "stage2_overlay:/bin/mzd-carrier must be a regular static ARM32 ELF, not a symlink"
                .to_string(),
        ));
    }
    if let Some(carrier) = files.get("bin/mzd-carrier") {
        verify_static_arm32_elf(carrier, "stage2_overlay:/bin/mzd-carrier")?;
    }

    if symlinks.contains_key("lib/mzd-boot/oc_kexec_jump.ko") {
        return Err(PackError::Safety(
            "stage2_overlay:/lib/mzd-boot/oc_kexec_jump.ko must not be a symlink".to_string(),
        ));
    }
    let ko = files.get("lib/mzd-boot/oc_kexec_jump.ko").ok_or_else(|| {
        PackError::Safety(
            "stage2_overlay missing required /lib/mzd-boot/oc_kexec_jump.ko".to_string(),
        )
    })?;
    let ko_elf = Elf::parse(ko).map_err(|e| {
        PackError::Integrity(format!(
            "stage2_overlay:/lib/mzd-boot/oc_kexec_jump.ko invalid ELF: {e}"
        ))
    })?;
    if ko_elf.is_64
        || !ko_elf.little_endian
        || ko_elf.header.e_machine != EM_ARM
        || ko_elf.header.e_type != ET_REL
    {
        return Err(PackError::Safety(
            "stage2_overlay:/lib/mzd-boot/oc_kexec_jump.ko must be an ARM32 LE ET_REL object"
                .to_string(),
        ));
    }
    if !contains_bytes(ko, b"glkx_abi=v2_cached") || !contains_bytes(ko, b"glkx_stock_pid1=1") {
        return Err(PackError::Safety(
            "stage2_overlay:/lib/mzd-boot/oc_kexec_jump.ko missing required ABI markers"
                .to_string(),
        ));
    }
    Ok(())
}

/// Strictly verify `slot-initramfs`: non-XZ stream, regular static ARM32 `/init`, and all 4
/// required early-probe `/lib/firmware/` blobs including 1,113-byte `wl128x-nvs.bin`.
pub fn verify_slot_initramfs_strict(si_bytes: &[u8]) -> Result<(), PackError> {
    let entries = decode_initramfs_stream(si_bytes, MAX_DECOMPRESSED_BYTES, true)?;
    let (files, symlinks) = index_cpio_entries(entries)?;

    if symlinks.contains_key("init") {
        return Err(PackError::Safety(
            "slot_initramfs:/init must not be a symlink".to_string(),
        ));
    }
    let init = files.get("init").ok_or_else(|| {
        PackError::Safety("slot_initramfs missing required /init binary".to_string())
    })?;
    if init.is_empty() {
        return Err(PackError::Safety(
            "slot_initramfs:/init is empty".to_string(),
        ));
    }
    if init.starts_with(b"\x7fELF") {
        verify_static_arm32_elf(init, "slot_initramfs:/init")?;
    }
    verify_required_firmware(
        &files,
        &symlinks,
        SLOT_INITRAMFS_REQUIRED_FW,
        "slot_initramfs",
    )
}

fn verify_cprxd_elf_bytes(bytes: &[u8], label: &str) -> Result<(), PackError> {
    let elf = Elf::parse(bytes)
        .map_err(|e| PackError::Integrity(format!("{label}: invalid ELF: {e}")))?;
    if elf.is_64 || !elf.little_endian || elf.header.e_machine != EM_ARM {
        return Err(PackError::Safety(format!(
            "{label}: expected 32-bit little-endian ARM ELF"
        )));
    }
    if !elf.libraries.contains(&"libdbus-1.so.3") {
        return Err(PackError::Safety(format!(
            "{label}: missing DT_NEEDED libdbus-1.so.3 (BlueZ D-Bus support required)"
        )));
    }
    const EIR_UUID: &[u8] = b"ec884348-cd41-40a2-9727-575d50bf1fd3";
    const STAGE_TOK: &[u8] = b"bluez_profiles_ready";
    if !contains_bytes(bytes, EIR_UUID) {
        return Err(PackError::Safety(format!(
            "{label}: missing CarPlay EIR UUID marker"
        )));
    }
    if !contains_bytes(bytes, STAGE_TOK) {
        return Err(PackError::Safety(format!(
            "{label}: missing bluez_profiles_ready marker"
        )));
    }
    Ok(())
}

fn verify_cprxd_manifest(
    files: &BTreeMap<String, Vec<u8>>,
    symlinks: &BTreeMap<String, String>,
    require_manifest: bool,
) -> Result<(), PackError> {
    if files.contains_key(RETIRED_CPRXD_SH_PATH) || symlinks.contains_key(RETIRED_CPRXD_SH_PATH) {
        return Err(PackError::Safety(format!(
            "initramfs:/{RETIRED_CPRXD_SH_PATH} is retired; ship declarative /{CPRXD_MANIFEST_PATH} instead"
        )));
    }
    if symlinks.contains_key(CPRXD_MANIFEST_PATH) {
        return Err(PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} must be a regular file, not a symlink"
        )));
    }
    let Some(raw) = files.get(CPRXD_MANIFEST_PATH) else {
        if require_manifest {
            return Err(PackError::Safety(format!(
                "initramfs contains cprxd ELF binary without regular /{CPRXD_MANIFEST_PATH} manifest; compose etc/mzd/services.d/cprxd.toml via [guest] rootfs so mzd-init starts cprxd"
            )));
        }
        return Ok(());
    };
    let text = std::str::from_utf8(raw).map_err(|_| {
        PackError::Safety(format!("initramfs:/{CPRXD_MANIFEST_PATH} invalid UTF-8"))
    })?;
    let active: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    if active.contains("/var/lib/mzd/cprxd") {
        return Err(PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} references retired unpersisted /var/lib/mzd/cprxd"
        )));
    }
    let doc: toml::Value = toml::from_str(text).map_err(|e| {
        PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} invalid TOML: {e}"
        ))
    })?;
    let service = doc
        .get("service")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| {
            PackError::Safety(format!(
                "initramfs:/{CPRXD_MANIFEST_PATH} missing [service] table"
            ))
        })?;
    let svc_name = service
        .get("name")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    let svc_exec = service
        .get("exec")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    if svc_name.trim().is_empty() || svc_exec.trim().is_empty() {
        return Err(PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} [service] requires non-empty name and exec"
        )));
    }
    let env = doc
        .get("env")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| {
            PackError::Safety(format!(
                "initramfs:/{CPRXD_MANIFEST_PATH} missing [env] table"
            ))
        })?;
    let homekit = env
        .get("CPRX_HOMEKIT")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    if !homekit.starts_with("/var/lib/greenlight/carplay") {
        return Err(PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} must point CPRX_HOMEKIT into /var/lib/greenlight/carplay"
        )));
    }
    let name = env
        .get("CPRX_NAME")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    if name.trim().is_empty() {
        return Err(PackError::Safety(format!(
            "initramfs:/{CPRXD_MANIFEST_PATH} missing CPRX_NAME entry in [env]"
        )));
    }
    Ok(())
}

fn verify_mesa_profile_if_drivers_present(
    files: &BTreeMap<String, Vec<u8>>,
    symlinks: &BTreeMap<String, String>,
) -> Result<(), PackError> {
    let has_mesa = files.keys().chain(symlinks.keys()).any(|p| {
        let base = p.rsplit('/').next().unwrap_or(p);
        base == "etnaviv_dri.so" || (base.starts_with("libgallium-") && base.contains(".so"))
    });
    if !has_mesa {
        return Ok(());
    }
    for &p in MESA_PROFILE_PATHS {
        if symlinks.contains_key(p) {
            return Err(PackError::Safety(format!(
                "initramfs:/{p} must be a regular file, not a symlink"
            )));
        }
    }
    let present: Vec<&str> = MESA_PROFILE_PATHS
        .iter()
        .copied()
        .filter(|p| files.contains_key(*p))
        .collect();
    if present.is_empty() {
        return Err(PackError::Safety(
            "initramfs contains Mesa drivers but is missing /usr/share/{mzd,greenlight}/mesa-profile.txt"
                .to_string(),
        ));
    }
    for p in present {
        let txt = std::str::from_utf8(&files[p]).unwrap_or("");
        if !txt.lines().any(|l| l.trim() == "shader_cache=enabled") {
            return Err(PackError::Safety(format!(
                "initramfs:/{p} missing shader_cache=enabled"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
fn verify_guest_initramfs_strict(ir_bytes: &[u8]) -> Result<(), PackError> {
    verify_guest_initramfs_with_required(ir_bytes, true, &[] as &[&str])
}

fn validate_required_initramfs_path(raw: &str) -> Result<String, PackError> {
    if raw.is_empty()
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.split('/').any(|seg| seg == "..")
    {
        return Err(PackError::Safety(format!(
            "invalid --require-initramfs-file path `{raw}`"
        )));
    }
    norm_rel(raw)
        .ok_or_else(|| PackError::Safety(format!("invalid --require-initramfs-file path `{raw}`")))
}

fn verify_required_initramfs_files(
    files: &BTreeMap<String, Vec<u8>>,
    symlinks: &BTreeMap<String, String>,
    required: &[impl AsRef<str>],
) -> Result<(), PackError> {
    for raw in required {
        let rel = validate_required_initramfs_path(raw.as_ref())?;
        if symlinks.contains_key(&rel) {
            return Err(PackError::Safety(format!(
                "initramfs:/{rel} must be a regular file, not a symlink"
            )));
        }
        let blob = files.get(&rel).ok_or_else(|| {
            PackError::Safety(format!("initramfs missing required regular file `/{rel}`"))
        })?;
        if blob.is_empty() {
            return Err(PackError::Safety(format!(
                "initramfs required file `/{rel}` is empty"
            )));
        }
    }
    Ok(())
}

/// Decode a guest `initramfs` stream once, assert every `required_files` path exists as a
/// non-empty regular file, and optionally run full `--strict-consumer` inner checks.
pub fn verify_guest_initramfs_with_required(
    ir_bytes: &[u8],
    strict_consumer: bool,
    required_files: &[impl AsRef<str>],
) -> Result<(), PackError> {
    let entries = decode_initramfs_stream(ir_bytes, MAX_DECOMPRESSED_BYTES, false)?;
    let (files, symlinks) = index_cpio_entries(entries)?;
    verify_required_initramfs_files(&files, &symlinks, required_files)?;
    if !strict_consumer {
        return Ok(());
    }

    let has_wl = [WL128X_NVS, WL128X_FW_SR, WL128X_FW_MR]
        .iter()
        .any(|p| files.contains_key(*p) || symlinks.contains_key(*p));
    if has_wl {
        verify_required_firmware(&files, &symlinks, &[WL128X_NVS], "initramfs")?;
        if files.contains_key(WL128X_FW_SR) || symlinks.contains_key(WL128X_FW_SR) {
            verify_required_firmware(&files, &symlinks, &[WL128X_FW_SR], "initramfs")?;
        }
        if files.contains_key(WL128X_FW_MR) || symlinks.contains_key(WL128X_FW_MR) {
            verify_required_firmware(&files, &symlinks, &[WL128X_FW_MR], "initramfs")?;
        }
    }

    verify_mesa_profile_if_drivers_present(&files, &symlinks)?;

    let mut checked = BTreeSet::new();
    for &cpath in CPRXD_CANONICAL_PATHS {
        if files.contains_key(cpath) || symlinks.contains_key(cpath) {
            let (tgt, blob) = resolve_confined_link(cpath, "", &files, &symlinks)
                .map_err(|e| PackError::Safety(format!("initramfs cprxd symlink invalid: {e}")))?;
            verify_cprxd_elf_bytes(blob, &format!("initramfs:/{cpath}"))?;
            checked.insert(tgt);
        }
    }
    for (path, blob) in &files {
        if !checked.contains(path)
            && path.rsplit('/').next() == Some("cprxd")
            && blob.starts_with(b"\x7fELF")
        {
            verify_cprxd_elf_bytes(blob, &format!("initramfs:/{path}"))?;
            checked.insert(path.clone());
        }
    }
    verify_cprxd_manifest(&files, &symlinks, !checked.is_empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_guest_initramfs_strict;
    use option_a2_ffx00::cpio::{CpioEntry, build_newc_archive};

    #[test]
    fn verifies_declarative_cprxd_toml_and_rejects_retired_sh() {
        let good_toml = b"[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n\n[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\nCPRX_NAME = \"{bt_alias}\"\n";
        let ok_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o100_644,
            data: good_toml,
        }])
        .unwrap();
        verify_guest_initramfs_strict(&ok_cpio).unwrap();

        let retired_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.sh",
            mode: 0o100_755,
            data: b"#!/bin/sh\n",
        }])
        .unwrap();
        let err = verify_guest_initramfs_strict(&retired_cpio).unwrap_err();
        assert!(err.to_string().contains("retired"), "got: {err}");

        let bad_path_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o100_644,
            data: b"[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n[env]\nCPRX_HOMEKIT = \"/var/lib/mzd/cprxd/homekit.bin\"\nCPRX_NAME = \"Mazda\"\n",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&bad_path_cpio).is_err());

        let missing_service_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o100_644,
            data: b"[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\nCPRX_NAME = \"Mazda\"\n",
        }])
        .unwrap();
        let svc_err = verify_guest_initramfs_strict(&missing_service_cpio).unwrap_err();
        assert!(svc_err.to_string().contains("[service]"), "got: {svc_err}");

        let missing_name_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o100_644,
            data: b"[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\n",
        }])
        .unwrap();
        let name_err = verify_guest_initramfs_strict(&missing_name_cpio).unwrap_err();
        assert!(
            name_err.to_string().contains("CPRX_NAME"),
            "got: {name_err}"
        );

        let sym_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o120_777,
            data: b"/tmp/evil.toml",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&sym_cpio).is_err());
    }

    #[test]
    fn verifies_wl128x_sr_firmware_and_nvs_in_guest_initramfs() {
        let valid_nvs = vec![0x11u8; super::WL128X_NVS_BYTES];
        let ok_cpio = build_newc_archive(&[
            CpioEntry {
                name: super::WL128X_NVS,
                mode: 0o100_644,
                data: &valid_nvs,
            },
            CpioEntry {
                name: super::WL128X_FW_SR,
                mode: 0o100_644,
                data: b"SRFW",
            },
        ])
        .unwrap();
        verify_guest_initramfs_strict(&ok_cpio).unwrap();

        let empty_sr = build_newc_archive(&[
            CpioEntry {
                name: super::WL128X_NVS,
                mode: 0o100_644,
                data: &valid_nvs,
            },
            CpioEntry {
                name: super::WL128X_FW_SR,
                mode: 0o100_644,
                data: b"",
            },
        ])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&empty_sr).is_err());

        let sr_without_nvs = build_newc_archive(&[CpioEntry {
            name: super::WL128X_FW_SR,
            mode: 0o100_644,
            data: b"SRFW",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&sr_without_nvs).is_err());
    }

    fn make_valid_cprxd_elf() -> Vec<u8> {
        let dyn_off = 128u32;
        let str_off = 192u32;
        let mut strtab = vec![0u8];
        let lib_off = strtab.len() as u32;
        strtab.extend_from_slice(b"libdbus-1.so.3\0");
        let total_len = (str_off as usize) + strtab.len() + 128;
        let mut b = vec![0u8; total_len];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 1; // ELFCLASS32
        b[5] = 1; // ELFDATA2LSB
        b[6] = 1; // EV_CURRENT
        b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[28..32].copy_from_slice(&52u32.to_le_bytes());
        b[40..42].copy_from_slice(&52u16.to_le_bytes());
        b[42..44].copy_from_slice(&32u16.to_le_bytes());
        b[44..46].copy_from_slice(&2u16.to_le_bytes());

        let p0 = 52;
        b[p0..p0 + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        b[p0 + 16..p0 + 20].copy_from_slice(&(total_len as u32).to_le_bytes());
        b[p0 + 20..p0 + 24].copy_from_slice(&(total_len as u32).to_le_bytes());
        b[p0 + 24..p0 + 28].copy_from_slice(&5u32.to_le_bytes());
        b[p0 + 28..p0 + 32].copy_from_slice(&0x1000u32.to_le_bytes());

        let p1 = 84;
        b[p1..p1 + 4].copy_from_slice(&2u32.to_le_bytes()); // PT_DYNAMIC
        b[p1 + 4..p1 + 8].copy_from_slice(&dyn_off.to_le_bytes());
        b[p1 + 8..p1 + 12].copy_from_slice(&dyn_off.to_le_bytes());
        b[p1 + 12..p1 + 16].copy_from_slice(&dyn_off.to_le_bytes());
        b[p1 + 16..p1 + 20].copy_from_slice(&32u32.to_le_bytes());
        b[p1 + 20..p1 + 24].copy_from_slice(&32u32.to_le_bytes());
        b[p1 + 24..p1 + 28].copy_from_slice(&6u32.to_le_bytes());
        b[p1 + 28..p1 + 32].copy_from_slice(&4u32.to_le_bytes());

        let d = dyn_off as usize;
        b[d..d + 4].copy_from_slice(&5u32.to_le_bytes());
        b[d + 4..d + 8].copy_from_slice(&str_off.to_le_bytes());
        b[d + 8..d + 12].copy_from_slice(&10u32.to_le_bytes());
        b[d + 12..d + 16].copy_from_slice(&(strtab.len() as u32).to_le_bytes());
        b[d + 16..d + 20].copy_from_slice(&1u32.to_le_bytes());
        b[d + 20..d + 24].copy_from_slice(&lib_off.to_le_bytes());

        let s = str_off as usize;
        b[s..s + strtab.len()].copy_from_slice(&strtab);
        b.extend_from_slice(b"ec884348-cd41-40a2-9727-575d50bf1fd3\0bluez_profiles_ready\0");
        b
    }

    #[test]
    fn cprxd_binary_requires_valid_regular_cprxd_toml_while_base_only_passes() {
        let elf = make_valid_cprxd_elf();
        let good_toml = b"[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n\n[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\nCPRX_NAME = \"{bt_alias}\"\n";

        // 1. Base-only image (neither cprxd ELF nor cprxd.toml) passes cleanly.
        let base_only = build_newc_archive(&[CpioEntry {
            name: "etc/hostname",
            mode: 0o100_644,
            data: b"mzd\n",
        }])
        .unwrap();
        verify_guest_initramfs_strict(&base_only).unwrap();

        // 2. cprxd ELF without etc/mzd/services.d/cprxd.toml MUST fail closed (#82).
        for bin_path in ["usr/bin/cprxd", "opt/sidecar/cprxd"] {
            let missing_manifest = build_newc_archive(&[CpioEntry {
                name: bin_path,
                mode: 0o100_755,
                data: &elf,
            }])
            .unwrap();
            let err = verify_guest_initramfs_strict(&missing_manifest).unwrap_err();
            assert!(
                err.to_string().contains("etc/mzd/services.d/cprxd.toml"),
                "expected missing cprxd.toml error for {bin_path}, got: {err}"
            );
        }

        // 3. cprxd ELF with symlinked or invalid cprxd.toml MUST fail closed.
        let sym_manifest = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: &elf,
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o120_777,
                data: b"/tmp/cprxd.toml",
            },
        ])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&sym_manifest).is_err());

        let invalid_manifest = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: &elf,
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o100_644,
                data: b"[service\nbroken toml",
            },
        ])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&invalid_manifest).is_err());

        // 4. cprxd ELF + valid regular etc/mzd/services.d/cprxd.toml passes cleanly.
        let valid_combo = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: &elf,
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o100_644,
                data: good_toml,
            },
        ])
        .unwrap();
        verify_guest_initramfs_strict(&valid_combo).unwrap();
    }

    #[test]
    fn enforces_required_initramfs_files_independently_of_strict_consumer() {
        let req = ["usr/bin/cprxd", "/etc/mzd/services.d/cprxd.toml"];
        let ok_cpio = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: b"bin",
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o100_644,
                data: b"[service]\n",
            },
        ])
        .unwrap();
        super::verify_guest_initramfs_with_required(&ok_cpio, false, &req).unwrap();

        let missing = build_newc_archive(&[CpioEntry {
            name: "usr/bin/cprxd",
            mode: 0o100_755,
            data: b"bin",
        }])
        .unwrap();
        let err = super::verify_guest_initramfs_with_required(&missing, false, &req)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("missing required regular file `/etc/mzd/services.d/cprxd.toml`"),
            "got: {err}"
        );

        let empty_file = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: b"",
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o100_644,
                data: b"[service]\n",
            },
        ])
        .unwrap();
        let err = super::verify_guest_initramfs_with_required(&empty_file, false, &req)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`/usr/bin/cprxd` is empty"), "got: {err}");

        let symlink_file = build_newc_archive(&[
            CpioEntry {
                name: "usr/bin/cprxd",
                mode: 0o100_755,
                data: b"bin",
            },
            CpioEntry {
                name: "etc/mzd/services.d/cprxd.toml",
                mode: 0o120_777,
                data: b"/tmp/x",
            },
        ])
        .unwrap();
        let err = super::verify_guest_initramfs_with_required(&symlink_file, false, &req)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "initramfs:/etc/mzd/services.d/cprxd.toml must be a regular file, not a symlink"
            ),
            "got: {err}"
        );

        for bad in ["", "..", "a/../usr/bin/cprxd", "usr/bin/cprxd/", "a\\b"] {
            let err = super::verify_guest_initramfs_with_required(&ok_cpio, false, &[bad])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("invalid --require-initramfs-file path"),
                "expected invalid-path error for `{bad}`, got: {err}"
            );
        }
    }
}
