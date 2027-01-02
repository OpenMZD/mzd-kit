// SPDX-License-Identifier: GPL-3.0-or-later
//! Inner archive and ELF verifiers for `mzd-pack verify --strict-consumer`:
//! - `stage2-overlay.cpio.gz`: valid gzip+CPIO, static ARM32 `/mzd-boot` + `/bin/mzd-carrier`,
//!   and `/lib/mzd-boot/oc_kexec_jump.ko`.
//! - `slot-initramfs`: valid non-XZ stream, static ARM32 `/init`, and required early-probe
//!   firmware (including exact 1,113-byte `wl128x-nvs.bin`).
//! - Guest `initramfs`: valid multi-frame stream, WL128x radio NVS/firmware sanity, Mesa
//!   `shader_cache=enabled` profile, and sidecar-agnostic `/etc/mzd/services.d/*.toml` manifest +
//!   ARM32 ELF sanity.

#![forbid(unsafe_code)]

use crate::PackError;
use crate::archive::decompress_gzip_bounded;
use crate::bsp::{
    CpioFileMap, CpioLinkMap, SLOT_INITRAMFS_REQUIRED_FW, WL128X_NVS, contains_bytes,
    decode_initramfs_stream, index_cpio_entries, norm_rel_posix, parse_all_newc_entries,
    resolve_confined_link, verify_required_firmware, verify_static_arm32_elf,
};
use goblin::elf::Elf;
use goblin::elf::header::{EM_ARM, ET_DYN, ET_EXEC, ET_REL};
use option_a2_ffx00::cpio::{CPIO_CRC_MAGIC, CPIO_NEWC_MAGIC};
use std::collections::BTreeSet;

const MAX_DECOMPRESSED_BYTES: usize = 512 * 1024 * 1024;
const WL128X_FW_MR: &str = "lib/firmware/ti-connectivity/wl128x-fw-5-mr.bin";
const WL128X_FW_SR: &str = "lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin";

const MESA_PROFILE_PATH: &str = "usr/share/mzd/mesa-profile.txt";
const SERVICES_D_PREFIX: &str = "etc/mzd/services.d/";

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
    let carrier = files.get("bin/mzd-carrier").ok_or_else(|| {
        PackError::Safety("stage2_overlay missing required /bin/mzd-carrier binary".to_string())
    })?;
    verify_static_arm32_elf(carrier, "stage2_overlay:/bin/mzd-carrier")?;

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
    verify_static_arm32_elf(init, "slot_initramfs:/init")?;
    verify_required_firmware(
        &files,
        &symlinks,
        SLOT_INITRAMFS_REQUIRED_FW,
        "slot_initramfs",
    )
}

fn verify_arm32_elf_bytes(bytes: &[u8], label: &str) -> Result<(), PackError> {
    let elf = Elf::parse(bytes)
        .map_err(|e| PackError::Integrity(format!("{label}: invalid ELF: {e}")))?;
    if elf.is_64
        || !elf.little_endian
        || elf.header.e_machine != EM_ARM
        || !matches!(elf.header.e_type, ET_EXEC | ET_DYN)
    {
        return Err(PackError::Safety(format!(
            "{label}: expected 32-bit little-endian ARM executable ELF (ET_EXEC/ET_DYN)"
        )));
    }
    Ok(())
}

fn validate_service_abs_path(path: &str, manifest: &str, field: &str) -> Result<String, PackError> {
    if !path.starts_with('/') || path.contains('\0') || path.split('/').any(|s| s == "..") {
        return Err(PackError::Safety(format!(
            "initramfs:/{manifest} {field} has unsafe path `{path}`"
        )));
    }
    norm_rel_posix(path).ok_or_else(|| {
        PackError::Safety(format!(
            "initramfs:/{manifest} {field} has unsafe path `{path}`"
        ))
    })
}

fn reject_run_mzd_quarantine(
    rel: &str,
    raw: &str,
    manifest: &str,
    field: &str,
) -> Result<(), PackError> {
    if rel == "run/mzd" || rel.starts_with("run/mzd/") {
        return Err(PackError::Safety(format!(
            "initramfs:/{manifest} {field} `{raw}` violates /run/mzd quarantine"
        )));
    }
    Ok(())
}

fn verify_services_d_manifests(
    files: &CpioFileMap,
    symlinks: &CpioLinkMap,
) -> Result<(), PackError> {
    for dir in ["etc", "etc/mzd", "etc/mzd/services.d"] {
        if symlinks.contains_key(dir) {
            return Err(PackError::Safety(format!(
                "initramfs:/{dir} must be a directory, not a symlink"
            )));
        }
    }
    for path in files.keys().chain(symlinks.keys()) {
        if path.starts_with(SERVICES_D_PREFIX) && path.ends_with(".sh") {
            return Err(PackError::Safety(format!(
                "initramfs:/{path} is retired; ship declarative /etc/mzd/services.d/<name>.toml instead"
            )));
        }
    }
    for path in symlinks.keys() {
        if path.starts_with(SERVICES_D_PREFIX) && path.ends_with(".toml") {
            return Err(PackError::Safety(format!(
                "initramfs:/{path} must be a regular file, not a symlink"
            )));
        }
    }

    let mut checked_bins = BTreeSet::new();
    for (path, raw) in files {
        if path.starts_with(SERVICES_D_PREFIX) && path.ends_with(".toml") {
            verify_one_service_manifest(path, raw, files, symlinks, &mut checked_bins)?;
        }
    }
    Ok(())
}

fn verify_service_dirs(doc: &toml::Value, path: &str) -> Result<(), PackError> {
    let Some(val) = doc.get("dirs") else {
        return Ok(());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| PackError::Safety(format!("initramfs:/{path} [[dirs]] must be an array")))?;
    for item in arr {
        let tbl = item.as_table().ok_or_else(|| {
            PackError::Safety(format!("initramfs:/{path} [[dirs]] entries must be tables"))
        })?;
        let dpath = tbl
            .get("path")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                PackError::Safety(format!(
                    "initramfs:/{path} [[dirs]] entry missing string `path`"
                ))
            })?;
        let drel = validate_service_abs_path(dpath, path, "[[dirs]].path")?;
        reject_run_mzd_quarantine(&drel, dpath, path, "[[dirs]].path")?;
        if let Some(mode_val) = tbl.get("mode") {
            let mode_s = mode_val.as_str().ok_or_else(|| {
                PackError::Safety(format!(
                    "initramfs:/{path} [[dirs]].mode must be an octal string"
                ))
            })?;
            let trimmed = mode_s.trim();
            let valid_octal = !trimmed.is_empty()
                && trimmed.bytes().all(|b| (b'0'..=b'7').contains(&b))
                && u32::from_str_radix(trimmed, 8).is_ok_and(|m| m <= 0o7777);
            if !valid_octal {
                return Err(PackError::Safety(format!(
                    "initramfs:/{path} [[dirs]].mode `{mode_s}` is not a valid 0000..=7777 octal mode"
                )));
            }
        }
    }
    Ok(())
}

fn verify_one_service_manifest(
    path: &str,
    raw: &[u8],
    files: &CpioFileMap,
    symlinks: &CpioLinkMap,
    checked_bins: &mut BTreeSet<String>,
) -> Result<(), PackError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| PackError::Safety(format!("initramfs:/{path} invalid UTF-8")))?;
    let doc: toml::Value = toml::from_str(text)
        .map_err(|e| PackError::Safety(format!("initramfs:/{path} invalid TOML: {e}")))?;
    let service = doc
        .get("service")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| PackError::Safety(format!("initramfs:/{path} missing [service] table")))?;
    let svc_name = service
        .get("name")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    if svc_name.is_empty()
        || matches!(svc_name, "." | "..")
        || !svc_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(PackError::Safety(format!(
            "initramfs:/{path} [service] requires valid name"
        )));
    }
    let svc_exec = service
        .get("exec")
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    if svc_exec.is_empty() {
        return Err(PackError::Safety(format!(
            "initramfs:/{path} [service] requires non-empty exec"
        )));
    }
    let mut exec_rels = vec![validate_service_abs_path(svc_exec, path, "[service].exec")?];
    if let Some(val) = service.get("fallback_exec") {
        let arr = val.as_array().ok_or_else(|| {
            PackError::Safety(format!(
                "initramfs:/{path} [service].fallback_exec must be an array of paths"
            ))
        })?;
        for item in arr {
            let fb = item.as_str().ok_or_else(|| {
                PackError::Safety(format!(
                    "initramfs:/{path} [service].fallback_exec entries must be strings"
                ))
            })?;
            exec_rels.push(validate_service_abs_path(
                fb,
                path,
                "[service].fallback_exec",
            )?);
        }
    }
    if let Some(val) = service.get("log_file") {
        let lf = val.as_str().ok_or_else(|| {
            PackError::Safety(format!(
                "initramfs:/{path} [service].log_file must be a string"
            ))
        })?;
        let lrel = validate_service_abs_path(lf, path, "[service].log_file")?;
        reject_run_mzd_quarantine(&lrel, lf, path, "[service].log_file")?;
    }
    verify_service_dirs(&doc, path)?;
    if let Some(val) = doc.get("env") {
        let tbl = val
            .as_table()
            .ok_or_else(|| PackError::Safety(format!("initramfs:/{path} [env] must be a table")))?;
        for (k, v) in tbl {
            if !v.is_str() {
                return Err(PackError::Safety(format!(
                    "initramfs:/{path} [env].{k} must be a string"
                )));
            }
        }
    }

    let mut found_exec = false;
    for rel in exec_rels {
        if files.contains_key(&rel) || symlinks.contains_key(&rel) {
            let (tgt, blob) = resolve_confined_link(&rel, "", files, symlinks).map_err(|e| {
                PackError::Safety(format!(
                    "initramfs:/{path} executable `/{rel}` symlink invalid: {e}"
                ))
            })?;
            if checked_bins.insert(tgt) {
                verify_arm32_elf_bytes(blob, &format!("initramfs:/{rel}"))?;
            }
            found_exec = true;
        }
    }
    if !found_exec {
        return Err(PackError::Safety(format!(
            "initramfs:/{path} declares executable `{svc_exec}` (or fallback_exec) not present in initramfs"
        )));
    }
    Ok(())
}

fn verify_mesa_profile_if_drivers_present(
    files: &CpioFileMap,
    symlinks: &CpioLinkMap,
) -> Result<(), PackError> {
    let has_mesa = files.keys().chain(symlinks.keys()).any(|p| {
        let base = p.rsplit('/').next().unwrap_or(p);
        base == "etnaviv_dri.so" || (base.starts_with("libgallium-") && base.contains(".so"))
    });
    if !has_mesa {
        return Ok(());
    }
    if symlinks.contains_key(MESA_PROFILE_PATH) {
        return Err(PackError::Safety(format!(
            "initramfs:/{MESA_PROFILE_PATH} must be a regular file, not a symlink"
        )));
    }
    let raw = files.get(MESA_PROFILE_PATH).ok_or_else(|| {
        PackError::Safety(format!(
            "initramfs contains Mesa drivers but is missing /{MESA_PROFILE_PATH}"
        ))
    })?;
    let txt = std::str::from_utf8(raw).unwrap_or("");
    if !txt.lines().any(|l| l.trim() == "shader_cache=enabled") {
        return Err(PackError::Safety(format!(
            "initramfs:/{MESA_PROFILE_PATH} missing shader_cache=enabled"
        )));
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
    norm_rel_posix(raw)
        .ok_or_else(|| PackError::Safety(format!("invalid --require-initramfs-file path `{raw}`")))
}

fn verify_required_initramfs_files(
    files: &CpioFileMap,
    symlinks: &CpioLinkMap,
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
    verify_services_d_manifests(&files, &symlinks)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_guest_initramfs_strict;
    use option_a2_ffx00::cpio::{CpioEntry, build_newc_archive};

    fn make_minimal_arm32_elf() -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 1; // ELFCLASS32
        b[5] = 1; // ELFDATA2LSB
        b[6] = 1; // EV_CURRENT
        b[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[40..42].copy_from_slice(&52u16.to_le_bytes());
        b
    }

    #[test]
    fn verifies_sidecar_agnostic_services_d_toml_and_rejects_sh_or_quarantine_escape() {
        let arm_elf = make_minimal_arm32_elf();
        let aarxd_toml = b"[service]\nname = \"aarxd\"\nexec = \"/usr/bin/aarxd\"\nlog_file = \"/tmp/aarxd.log\"\n\n[[dirs]]\npath = \"/run/aarxd\"\nmode = \"0750\"\n\n[[dirs]]\npath = \"/var/lib/mzd/sidecars/aarxd\"\nmode = \"0700\"\n\n[env]\nAARX_NAME = \"{bt_alias}\"\n";
        let ok_cpio = build_newc_archive(&[
            CpioEntry {
                name: "etc/mzd/services.d/aarxd.toml",
                mode: 0o100_644,
                data: aarxd_toml,
            },
            CpioEntry {
                name: "usr/bin/aarxd",
                mode: 0o100_755,
                data: &arm_elf,
            },
        ])
        .unwrap();
        verify_guest_initramfs_strict(&ok_cpio).unwrap();

        // Base-only image (no services.d manifests) passes cleanly.
        let base_only = build_newc_archive(&[CpioEntry {
            name: "etc/hostname",
            mode: 0o100_644,
            data: b"mzd\n",
        }])
        .unwrap();
        verify_guest_initramfs_strict(&base_only).unwrap();

        // Any retired services.d/*.sh hook (regular or symlink) fails closed.
        let retired_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/aarxd.sh",
            mode: 0o100_755,
            data: b"#!/bin/sh\n",
        }])
        .unwrap();
        let err = verify_guest_initramfs_strict(&retired_cpio).unwrap_err();
        assert!(err.to_string().contains("retired"), "got: {err}");

        // Quarantine escape into /run/mzd fails closed.
        let quarantine_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/bad.toml",
            mode: 0o100_644,
            data: b"[service]\nname = \"bad\"\nexec = \"/usr/bin/bad\"\n[[dirs]]\npath = \"/run/mzd/escape\"\nmode = \"0750\"\n",
        }])
        .unwrap();
        let q_err = verify_guest_initramfs_strict(&quarantine_cpio).unwrap_err();
        assert!(q_err.to_string().contains("/run/mzd"), "got: {q_err}");

        // Missing [service] table fails closed.
        let missing_service_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o100_644,
            data: b"[env]\nCPRX_NAME = \"Mazda\"\n",
        }])
        .unwrap();
        let svc_err = verify_guest_initramfs_strict(&missing_service_cpio).unwrap_err();
        assert!(svc_err.to_string().contains("[service]"), "got: {svc_err}");

        // Symlinked services.d/*.toml fails closed.
        let sym_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/cprxd.toml",
            mode: 0o120_777,
            data: b"/tmp/evil.toml",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&sym_cpio).is_err());

        // Broken TOML fails closed.
        let broken_toml = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/aarxd.toml",
            mode: 0o100_644,
            data: b"[service\nbroken toml",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&broken_toml).is_err());

        // Declared executable present as non-ARM32 ELF (e.g. x86_64 host binary) fails closed.
        let mut x86_elf = vec![0u8; 64];
        x86_elf[0..4].copy_from_slice(b"\x7fELF");
        x86_elf[4] = 2; // ELFCLASS64
        x86_elf[5] = 1; // ELFDATA2LSB
        x86_elf[6] = 1; // EV_CURRENT
        x86_elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        x86_elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        x86_elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        x86_elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize (ELF64)
        let wrong_arch = build_newc_archive(&[
            CpioEntry {
                name: "etc/mzd/services.d/aarxd.toml",
                mode: 0o100_644,
                data: aarxd_toml,
            },
            CpioEntry {
                name: "usr/bin/aarxd",
                mode: 0o100_755,
                data: &x86_elf,
            },
        ])
        .unwrap();
        let arch_err = verify_guest_initramfs_strict(&wrong_arch).unwrap_err();
        assert!(arch_err.to_string().contains("ARM"), "got: {arch_err}");
    }

    #[test]
    fn rejects_orphan_non_exec_quarantine_bypass_and_invalid_service_modes() {
        let arm_elf = make_minimal_arm32_elf();
        let aarxd_toml = "[service]\nname = \"aarxd\"\nexec = \"/usr/bin/aarxd\"\n";
        let pack_svc = |toml: &str, bin: &[u8]| {
            build_newc_archive(&[
                CpioEntry {
                    name: "etc/mzd/services.d/aarxd.toml",
                    mode: 0o100_644,
                    data: toml.as_bytes(),
                },
                CpioEntry {
                    name: "usr/bin/aarxd",
                    mode: 0o100_755,
                    data: bin,
                },
            ])
            .unwrap()
        };

        // Orphan manifest with no matching exec/fallback_exec in initramfs MUST fail closed.
        let orphan_cpio = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d/aarxd.toml",
            mode: 0o100_644,
            data: aarxd_toml.as_bytes(),
        }])
        .unwrap();
        let orphan_err = verify_guest_initramfs_strict(&orphan_cpio).unwrap_err();
        assert!(
            orphan_err.to_string().contains("not present in initramfs"),
            "got: {orphan_err}"
        );

        // Relocatable ARM32 ET_REL object as sidecar exec MUST fail closed.
        let mut et_rel = make_minimal_arm32_elf();
        et_rel[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
        let rel_err = verify_guest_initramfs_strict(&pack_svc(aarxd_toml, &et_rel)).unwrap_err();
        assert!(
            rel_err.to_string().contains("ET_EXEC/ET_DYN"),
            "got: {rel_err}"
        );

        // Non-canonical /run/mzd quarantine bypasses in [[dirs]].path or [service].log_file MUST fail closed.
        for bad_path in ["//run/mzd", "/run//mzd/x", "/run/./mzd", "/"] {
            let bad_dir_toml =
                format!("{aarxd_toml}[[dirs]]\npath = \"{bad_path}\"\nmode = \"0750\"\n");
            assert!(
                verify_guest_initramfs_strict(&pack_svc(&bad_dir_toml, &arm_elf)).is_err(),
                "expected rejection for [[dirs]].path `{bad_path}`"
            );
            let bad_log_toml = format!("{aarxd_toml}log_file = \"{bad_path}\"\n");
            assert!(
                verify_guest_initramfs_strict(&pack_svc(&bad_log_toml, &arm_elf)).is_err(),
                "expected rejection for [service].log_file `{bad_path}`"
            );
        }

        // Invalid service names ("." / ".."), invalid octal modes, and symlinked services.d dir MUST fail closed.
        for bad_name in [".", ".."] {
            let toml = format!("[service]\nname = \"{bad_name}\"\nexec = \"/usr/bin/aarxd\"\n");
            assert!(verify_guest_initramfs_strict(&pack_svc(&toml, &arm_elf)).is_err());
        }
        for bad_mode in ["", "+0750", "0888", "010000"] {
            let toml =
                format!("{aarxd_toml}[[dirs]]\npath = \"/run/aarxd\"\nmode = \"{bad_mode}\"\n");
            assert!(
                verify_guest_initramfs_strict(&pack_svc(&toml, &arm_elf)).is_err(),
                "expected octal mode rejection for `{bad_mode}`"
            );
        }
        let sym_dir = build_newc_archive(&[CpioEntry {
            name: "etc/mzd/services.d",
            mode: 0o120_777,
            data: b"/tmp/services.d",
        }])
        .unwrap();
        assert!(verify_guest_initramfs_strict(&sym_dir).is_err());
    }

    #[test]
    fn verifies_wl128x_sr_firmware_and_nvs_in_guest_initramfs() {
        let valid_nvs = vec![0x11u8; crate::bsp::WL128X_NVS_BYTES];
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

    #[test]
    fn stage2_overlay_and_slot_initramfs_strict_verifiers_fail_closed() {
        let mut static_arm32 = vec![0u8; 128];
        static_arm32[0..4].copy_from_slice(b"\x7fELF");
        static_arm32[4] = 1;
        static_arm32[5] = 1;
        static_arm32[6] = 1;
        static_arm32[16..18].copy_from_slice(&2u16.to_le_bytes());
        static_arm32[18..20].copy_from_slice(&40u16.to_le_bytes());
        static_arm32[20..24].copy_from_slice(&1u32.to_le_bytes());
        static_arm32[40..42].copy_from_slice(&52u16.to_le_bytes());

        // Missing /bin/mzd-carrier in stage2-overlay MUST fail closed.
        let mut ko = static_arm32.clone();
        ko[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
        ko.extend_from_slice(b"glkx_abi=v2_cached\0glkx_stock_pid1=1\0");
        let missing_carrier = build_newc_archive(&[
            CpioEntry {
                name: "mzd-boot",
                mode: 0o100_755,
                data: &static_arm32,
            },
            CpioEntry {
                name: "lib/mzd-boot/oc_kexec_jump.ko",
                mode: 0o100_644,
                data: &ko,
            },
        ])
        .unwrap();
        let err = super::verify_stage2_overlay_strict(&missing_carrier)
            .unwrap_err()
            .to_string();
        assert!(err.contains("/bin/mzd-carrier"), "got: {err}");

        // Non-ELF /init in slot-initramfs MUST fail closed.
        let nvs = vec![0x11u8; crate::bsp::WL128X_NVS_BYTES];
        let shell_slot_init = build_newc_archive(&[
            CpioEntry {
                name: "init",
                mode: 0o100_755,
                data: b"#!/bin/sh\necho hi\n",
            },
            CpioEntry {
                name: crate::bsp::WL128X_NVS,
                mode: 0o100_644,
                data: &nvs,
            },
            CpioEntry {
                name: "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
                mode: 0o100_644,
                data: b"BTS",
            },
            CpioEntry {
                name: "lib/firmware/v4l-coda960-imx6q.bin",
                mode: 0o100_644,
                data: b"VPU",
            },
            CpioEntry {
                name: "lib/firmware/regulatory.db",
                mode: 0o100_644,
                data: b"REG",
            },
        ])
        .unwrap();
        let err = super::verify_slot_initramfs_strict(&shell_slot_init)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid ELF"), "got: {err}");
    }
}
