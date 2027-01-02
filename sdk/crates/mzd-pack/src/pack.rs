// SPDX-License-Identifier: GPL-3.0-or-later
//! Live-USB & Two-Stage guest packing pipeline (`pack_guest`).

use crate::archive::{write_dir_to_tar_zst, write_dir_to_zip, write_entries_to_zip};
use crate::base::{ExtractedBase, extract_and_verify_base};
use crate::compat::{CompatCheckInput, check_compatibility, discover_cargo_sdk_deps, tool_semver};
use crate::manifest::{GuestManifest, KitLock, parse_guest_manifest_with_options, parse_kit_lock};
use crate::overlay::{
    append_compressed_overlay_with_speed, append_overlay_to_initramfs,
    build_guest_overlay_cpio_with_binary, build_layers_overlay_cpio,
};
use crate::{
    INSTALL_TIPS_REL_PATH, MAX_GUEST_OVERLAY_BYTES, MAX_SLOT_INITRAMFS_BYTES,
    MAX_STAGE2_OVERLAY_BYTES, OutputFormat, PackError, PackOptions, PackReport, is_valid_arm32_elf,
    read_regular_no_symlink, sha256_bytes, stream_copy_regular_hashed, write_file_strict,
    write_sha256sums,
};
use mzd_boot_kexec::kexec::BUNDLE_README_TEXT;
use mzd_boot_kexec::manifest::{
    BUNDLE_MANIFEST_FILENAME, BUNDLE_README_FILENAME, BootManifest, EscapeHatch, KexecMode,
    LiveUsbManifest, MANIFEST_SCHEMA_V2, MAX_VERSION_BYTES, SafeRelPath, SafetyPolicy,
    Sha256Manifest, parse_bundle_manifest, parse_manifest,
};
use mzd_boot_kexec::sha256::Digest;
use mzd_boot_layout::SlotInitramfsFormat;
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::cpio::{CPIO_MODE_REG_EXEC, CpioEntry, build_newc_archive};
use option_a2_ffx00::tar_stream::{
    TarTreePolicy, archive_dir_to_tar_with_policy, validate_tar_file_header,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Optional single-pass archive outputs and local dev/Layer-1 overrides for `pack_guest_with_extras`.
#[derive(Debug, Clone, Default)]
pub struct PackExtras {
    pub version_override: Option<String>,
    pub diag: bool,
    pub fast: bool,
    pub out_zip: Option<PathBuf>,
    pub out_tar_zst: Option<PathBuf>,
    pub override_layer1_bins: BTreeMap<String, PathBuf>,
    pub override_init_dir: Option<PathBuf>,
    pub override_kernel: Option<PathBuf>,
    pub override_dtb: Option<PathBuf>,
}

fn layer1_override_cpio_path(name: &str) -> Result<String, PackError> {
    let target = match name {
        "mzd-init" => "init",
        "mzdd" => "bin/mzdd",
        "mzd-boot" => "bin/mzd-boot",
        "mzd-carrier" => "bin/mzd-carrier",
        "mzd-cam" => "usr/bin/mzd-cam",
        "mzd-vpu" => "usr/bin/mzd-vpu",
        "mzd-persist" => "usr/bin/mzd-persist",
        "mzdctl" => "usr/bin/mzdctl",
        "mzd-check" => "usr/bin/mzd-check",
        "mzd-net" => "usr/sbin/mzd-net",
        "mzd-diag" => "usr/sbin/mzd-diag",
        other => other.trim_start_matches('/'),
    };
    if target.is_empty()
        || target.contains('\\')
        || target.contains('\0')
        || target
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(PackError::Safety(format!(
            "unsafe --override-layer1-bin target `{name}`"
        )));
    }
    Ok(target.to_string())
}

fn build_dev_override_cpio(
    extras: &PackExtras,
    allow_host_binary: bool,
) -> Result<Vec<u8>, PackError> {
    let mut staged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (name, path) in &extras.override_layer1_bins {
        let target = layer1_override_cpio_path(name)?;
        let bytes = read_regular_no_symlink(path, MAX_GUEST_OVERLAY_BYTES)?;
        if !allow_host_binary && bytes.starts_with(b"\x7fELF") && !is_valid_arm32_elf(&bytes) {
            return Err(PackError::Safety(format!(
                "--override-layer1-bin `{name}` ({}) is not a 32-bit LE ARM ELF",
                path.display()
            )));
        }
        staged.insert(target, bytes);
    }
    if let Some(ref init_dir) = extras.override_init_dir {
        let meta = fs::symlink_metadata(init_dir)
            .map_err(|e| PackError::Io(format!("stat {}: {e}", init_dir.display())))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(PackError::Safety(format!(
                "--override-init-dir must be a non-symlink directory: {}",
                init_dir.display()
            )));
        }
        let init_bin = init_dir.join("init");
        if init_bin.exists() {
            staged.insert(
                "init".to_string(),
                read_regular_no_symlink(&init_bin, 2 * 1024 * 1024)?,
            );
        }
        let mut names: Vec<String> = fs::read_dir(init_dir)
            .map_err(|e| PackError::Io(format!("read_dir {}: {e}", init_dir.display())))?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".sh"))
            .collect();
        names.sort();
        for name in names {
            let bytes = read_regular_no_symlink(&init_dir.join(&name), 2 * 1024 * 1024)?;
            staged.insert(format!("etc/mzd/init/{name}"), bytes);
        }
    }
    if staged.is_empty() {
        return Ok(Vec::new());
    }
    let entries: Vec<CpioEntry<'_>> = staged
        .iter()
        .map(|(k, v)| CpioEntry {
            name: k.as_str(),
            mode: CPIO_MODE_REG_EXEC,
            data: v.as_slice(),
        })
        .collect();
    build_newc_archive(&entries)
        .map_err(|e| PackError::Safety(format!("dev override CPIO build failed: {e}")))
}

struct ResolvedTwoStageRaw {
    stage1: Option<(String, Vec<u8>)>,
    stage2_overlay: Option<(String, Vec<u8>)>,
}

fn is_unified_installable_initramfs(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
        || bytes.starts_with(b"070701")
        || bytes.starts_with(b"070702")
}

/// Resolve and pre-validate optional Two-Stage (`#37 + #38`) payloads BEFORE touching `opts.out_dir`
/// so missing pairing or non-extractable initramfs without `rootfs.tar` fails closed without
/// writing partial files.
fn resolve_two_stage_raw(
    opts: &PackOptions,
    base: &ExtractedBase,
) -> Result<ResolvedTwoStageRaw, PackError> {
    if opts.stage1_bin.is_some() != opts.stage2_overlay.is_some()
        && (base.stage1_bin.is_none() || base.stage2_overlay.is_none())
    {
        return Err(PackError::Safety(
            "--stage1-bin and --stage2-overlay must be supplied together".to_string(),
        ));
    }

    let stage1: Option<(String, Vec<u8>)> = if let Some(ref s1_path) = opts.stage1_bin {
        let bytes = read_regular_no_symlink(s1_path, MZD1_MAX_BYTES)?;
        Some(("mzd-stage1.bin".to_string(), bytes))
    } else {
        base.stage1_bin.clone()
    };
    let stage2_overlay: Option<(String, Vec<u8>)> = if let Some(ref ov_path) = opts.stage2_overlay {
        let bytes = read_regular_no_symlink(ov_path, MAX_STAGE2_OVERLAY_BYTES)?;
        let out_name = if bytes.starts_with(&[0x1f, 0x8b]) {
            "stage2-overlay.cpio.gz".to_string()
        } else {
            "stage2-overlay.cpio".to_string()
        };
        Some((out_name, bytes))
    } else {
        base.stage2_overlay.clone()
    };
    if stage1.is_some() != stage2_overlay.is_some() {
        return Err(PackError::Safety(
            "stage1_bin and stage2_overlay must be supplied together (cannot pack only one half of Two-Stage mzd-boot)".to_string(),
        ));
    }
    if (stage1.is_some() || stage2_overlay.is_some())
        && opts.rootfs_dir.is_none()
        && opts.rootfs_tar.is_none()
        && !opts.allow_live_only_no_rootfs
        && !is_unified_installable_initramfs(&base.initramfs)
    {
        return Err(PackError::Safety(
            "Two-Stage bundle with non-zstd/non-newc base initramfs requires --rootfs-dir or --rootfs-tar so Mazda Boot install/update can extract rootfs.tar (pass --live-only-no-rootfs to opt out for live-only bundles)".to_string(),
        ));
    }

    Ok(ResolvedTwoStageRaw {
        stage1,
        stage2_overlay,
    })
}

struct ValidatedTwoStage {
    stage1: Option<(String, Vec<u8>, Digest, String)>,
    stage2_overlay: Option<(String, Vec<u8>, Digest)>,
    slot_initramfs: Option<(String, Vec<u8>, Digest)>,
}

fn validate_two_stage_and_slot_payloads(
    opts: &PackOptions,
    base: &ExtractedBase,
    raw: ResolvedTwoStageRaw,
) -> Result<ValidatedTwoStage, PackError> {
    let stage1 = if let Some((name, bytes)) = raw.stage1 {
        let hdr = parse_and_verify_mzd1(&bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
        let digest = sha256_bytes(&bytes);
        Some((name, bytes, digest, hdr.semver_string()))
    } else {
        None
    };

    let stage2_overlay = if let Some((name, bytes)) = raw.stage2_overlay {
        if bytes.len() < 16 || bytes.len() > MAX_STAGE2_OVERLAY_BYTES {
            return Err(PackError::Safety(format!(
                "stage2_overlay size {} outside [16, {MAX_STAGE2_OVERLAY_BYTES}]",
                bytes.len()
            )));
        }
        let valid_magic = bytes.starts_with(&[0x1f, 0x8b])
            || bytes.starts_with(b"070701")
            || bytes.starts_with(b"070702");
        if !valid_magic {
            return Err(PackError::Safety(
                "stage2_overlay must be a gzipped or uncompressed SVR4 newc CPIO archive"
                    .to_string(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        Some((name, bytes, digest))
    } else {
        None
    };

    let slot_ir_raw: Option<(String, Vec<u8>)> = if let Some(ref si_path) = opts.slot_initramfs {
        let bytes = read_regular_no_symlink(si_path, MAX_SLOT_INITRAMFS_BYTES)?;
        let out_name = SlotInitramfsFormat::classify_magic(&bytes)
            .map(SlotInitramfsFormat::usb_stick_filename)
            .unwrap_or("slot-initramfs.cpio")
            .to_string();
        Some((out_name, bytes))
    } else {
        base.slot_initramfs.clone()
    };

    let slot_initramfs = if let Some((name, bytes)) = slot_ir_raw {
        if bytes.len() < 16 || bytes.len() > MAX_SLOT_INITRAMFS_BYTES {
            return Err(PackError::Safety(format!(
                "slot_initramfs size {} outside [16, {MAX_SLOT_INITRAMFS_BYTES}]",
                bytes.len()
            )));
        }
        if SlotInitramfsFormat::classify_magic(&bytes).is_none() {
            return Err(PackError::Safety(
                "slot_initramfs must be an lz4-legacy/zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                    .to_string(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        Some((name, bytes, digest))
    } else {
        None
    };

    Ok(ValidatedTwoStage {
        stage1,
        stage2_overlay,
        slot_initramfs,
    })
}

fn stage_two_stage_and_slot_files(
    usb_dir: &Path,
    validated: &ValidatedTwoStage,
) -> Result<(), PackError> {
    if let Some((name, bytes, _, _)) = &validated.stage1 {
        write_file_strict(&usb_dir.join(name), bytes)?;
    }
    if let Some((name, bytes, _)) = &validated.stage2_overlay {
        write_file_strict(&usb_dir.join(name), bytes)?;
    }
    if let Some((name, bytes, _)) = &validated.slot_initramfs {
        write_file_strict(&usb_dir.join(name), bytes)?;
    }
    Ok(())
}

fn bundle_cpio_ext(bytes: &[u8], label: &str) -> Result<&'static str, PackError> {
    match SlotInitramfsFormat::classify_magic(bytes) {
        Some(SlotInitramfsFormat::Zstd) => Ok("cpio.zst"),
        Some(SlotInitramfsFormat::Lz4Legacy) => Ok("cpio.lz4"),
        Some(SlotInitramfsFormat::Gzip) => Ok("cpio.gz"),
        Some(SlotInitramfsFormat::NewcCpio) => Ok("cpio"),
        None => Err(PackError::Safety(format!(
            "{label} has unrecognized initramfs magic (expected zstd, lz4-legacy, gzip, or SVR4 newc CPIO)"
        ))),
    }
}

fn validate_bundle_version(raw: Option<&str>) -> Result<Option<String>, PackError> {
    let Some(v) = raw else {
        return Ok(None);
    };
    if v.is_empty() {
        return Ok(None);
    }
    if v.len() > MAX_VERSION_BYTES
        || !v.is_ascii()
        || v.bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(PackError::Safety(format!(
            "invalid guest version `{v}` (expected 1..={MAX_VERSION_BYTES} printable non-whitespace ASCII)"
        )));
    }
    Ok(Some(v.to_string()))
}

fn write_mzd_bundle(
    out_mzd: &Path,
    guest: &GuestManifest,
    base: &ExtractedBase,
    final_initramfs: &[u8],
    validated: &ValidatedTwoStage,
) -> Result<LiveUsbManifest, PackError> {
    let cmu_board = if guest.board == "mazda-gen1" {
        "mazda-gen1-imx6q"
    } else {
        guest.board.as_str()
    };
    let zimage_sha = sha256_bytes(&base.zimage);
    let dtb_sha = sha256_bytes(&base.dtb);
    let initramfs_sha = sha256_bytes(final_initramfs);
    let ir_path = format!(
        "os/initramfs.{}",
        bundle_cpio_ext(final_initramfs, "initramfs")?
    );
    let kexec_entry = base
        .kexec_ko
        .as_ref()
        .map(|(_, bytes)| ("boot/kexec.ko", bytes.as_slice(), sha256_bytes(bytes)));
    let loader_entry = validated
        .stage1
        .as_ref()
        .map(|(_, bytes, dig, ver)| ("boot/loader.bin", bytes.as_slice(), *dig, ver.clone()));
    let recovery_entry = validated.stage2_overlay.as_ref().map(|(_, bytes, dig)| {
        let rel = if bytes.starts_with(&[0x1f, 0x8b]) {
            "boot/recovery.cpio.gz"
        } else {
            "boot/recovery.cpio"
        };
        (rel, bytes.as_slice(), *dig)
    });
    let early_init_entry = validated
        .slot_initramfs
        .as_ref()
        .map(|(_, bytes, dig)| {
            let rel = format!(
                "boot/early-init.{}",
                bundle_cpio_ext(bytes, "slot_initramfs")?
            );
            Ok::<_, PackError>((rel, bytes.as_slice(), *dig))
        })
        .transpose()?;

    let version = validate_bundle_version(guest.version.as_deref())?;
    let manifest = BootManifest {
        schema: MANIFEST_SCHEMA_V2,
        id: Some(guest.id.clone()),
        name: guest.name.clone(),
        version,
        mzd_boot_version: loader_entry.as_ref().map(|(_, _, _, v)| v.clone()),
        board: cmu_board.to_string(),
        kexec_mode: KexecMode::Staged,
        kexec_module: kexec_entry
            .as_ref()
            .map(|(p, _, _)| SafeRelPath::parse(p).expect("static path")),
        kernel: SafeRelPath::parse("os/zImage").expect("static path"),
        dtb: SafeRelPath::parse("os/board.dtb").expect("static path"),
        initramfs: Some(SafeRelPath::parse(&ir_path).expect("static path")),
        stage1_bin: loader_entry
            .as_ref()
            .map(|(p, _, _, _)| SafeRelPath::parse(p).expect("static path")),
        stage2_overlay: recovery_entry
            .as_ref()
            .map(|(p, _, _)| SafeRelPath::parse(p).expect("static path")),
        slot_initramfs: early_init_entry
            .as_ref()
            .map(|(p, _, _)| SafeRelPath::parse(p).expect("static path")),
        cmdline: guest.cmdline_extra.clone(),
        install_tips: guest.install_tips.clone(),
        sha256: Sha256Manifest {
            kexec_module: kexec_entry.as_ref().map(|(_, _, d)| *d),
            kernel: zimage_sha,
            dtb: dtb_sha,
            initramfs: Some(initramfs_sha),
            stage1_bin: loader_entry.as_ref().map(|(_, _, d, _)| *d),
            stage2_overlay: recovery_entry.as_ref().map(|(_, _, d)| *d),
            slot_initramfs: early_init_entry.as_ref().map(|(_, _, d)| *d),
            rootfs_tar: None,
        },
        safety: SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    };

    let toml_text = manifest.to_bundle_toml_string();
    let parsed = parse_bundle_manifest(&toml_text).map_err(|e| {
        PackError::Integrity(format!(
            "generated manifest.toml failed mzd-boot-kexec schema v2 verification: {e}"
        ))
    })?;

    let mut entries: Vec<(&str, &[u8])> = vec![
        (BUNDLE_README_FILENAME, BUNDLE_README_TEXT.as_bytes()),
        (BUNDLE_MANIFEST_FILENAME, toml_text.as_bytes()),
        ("os/zImage", base.zimage.as_slice()),
        ("os/board.dtb", base.dtb.as_slice()),
        (ir_path.as_str(), final_initramfs),
    ];
    if let Some((rel, bytes, _)) = kexec_entry {
        entries.push((rel, bytes));
    }
    if let Some((rel, bytes, _, _)) = &loader_entry {
        entries.push((rel, bytes));
    }
    if let Some((rel, bytes, _)) = recovery_entry {
        entries.push((rel, bytes));
    }
    if let Some((rel, bytes, _)) = &early_init_entry {
        entries.push((rel.as_str(), bytes));
    }
    write_entries_to_zip(&entries, out_mzd)?;
    Ok(LiveUsbManifest::from(parsed))
}

fn stage_rootfs_tar(
    usb_dir: &Path,
    opts: &PackOptions,
) -> Result<(Option<u64>, Option<Digest>), PackError> {
    if let Some(ref rf_dir) = opts.rootfs_dir {
        let meta = fs::symlink_metadata(rf_dir)
            .map_err(|e| PackError::Io(format!("stat {}: {e}", rf_dir.display())))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(PackError::Safety(format!(
                "--rootfs-dir {} must be a real non-symlink directory",
                rf_dir.display()
            )));
        }
        let dst_tar = usb_dir.join("rootfs.tar");
        let rep =
            archive_dir_to_tar_with_policy(rf_dir, &dst_tar, TarTreePolicy::OsRootfs, |_, _| {})
                .map_err(|e| PackError::Safety(format!("archive rootfs.tar failed: {e}")))?;
        if rep.file_count == 0 {
            let _ = fs::remove_file(&dst_tar);
            return Err(PackError::Safety(format!(
                "--rootfs-dir {} contains zero regular files",
                rf_dir.display()
            )));
        }
        Ok((Some(rep.tar_bytes), Some(Digest(rep.tar_sha256.0))))
    } else if let Some(ref rf_tar) = opts.rootfs_tar {
        validate_tar_file_header(rf_tar)
            .map_err(|e| PackError::Safety(format!("invalid --rootfs-tar: {e}")))?;
        let dst_tar = usb_dir.join("rootfs.tar");
        let (sz, rf_sha) = stream_copy_regular_hashed(rf_tar, &dst_tar)?;
        Ok((Some(sz), Some(rf_sha)))
    } else {
        Ok((None, None))
    }
}

struct CmuBootTomlInputs<'a> {
    guest: &'a GuestManifest,
    dtb_name: &'a str,
    initramfs_out_name: &'a str,
    zimage_sha: Digest,
    dtb_sha: Digest,
    initramfs_sha: Digest,
    kexec_staged: Option<(&'a str, Digest)>,
    two_stage: &'a ValidatedTwoStage,
    rootfs_tar_sha256: Option<Digest>,
    diag: bool,
}

fn render_cmu_boot_toml(inp: &CmuBootTomlInputs<'_>) -> String {
    let cmu_board = if inp.guest.board == "mazda-gen1" {
        "mazda-gen1-imx6q"
    } else {
        inp.guest.board.as_str()
    };
    let mut toml = format!(
        "schema = 1\nid = \"{}\"\nname = \"{}\"\n",
        inp.guest.id, inp.guest.name
    );
    if let Some(ref ver) = inp.guest.version {
        let v = ver.trim();
        if !v.is_empty() && v.is_ascii() && v.len() <= MAX_VERSION_BYTES {
            toml.push_str(&format!("version = \"{v}\"\n"));
        }
    }
    toml.push_str(&format!("board = \"{cmu_board}\"\n"));
    if let Some((ko_name, _)) = inp.kexec_staged {
        toml.push_str(&format!("kexec_module = \"{ko_name}\"\n"));
    }
    toml.push_str(&format!(
        "kernel = \"zImage\"\ndtb = \"{}\"\ninitramfs = \"{}\"\n",
        inp.dtb_name, inp.initramfs_out_name
    ));
    if let Some((ref s1_name, _, _, _)) = inp.two_stage.stage1 {
        toml.push_str(&format!("stage1_bin = \"{s1_name}\"\n"));
    }
    if let Some((ref ov_name, _, _)) = inp.two_stage.stage2_overlay {
        toml.push_str(&format!("stage2_overlay = \"{ov_name}\"\n"));
    }
    if let Some((ref si_name, _, _)) = inp.two_stage.slot_initramfs {
        toml.push_str(&format!("slot_initramfs = \"{si_name}\"\n"));
    }
    if let Some((_, _, _, ref s1_ver)) = inp.two_stage.stage1 {
        toml.push_str(&format!("mzd_boot_version = \"{s1_ver}\"\n"));
    }
    if let Some(ref extra) = inp.guest.cmdline_extra {
        toml.push_str(&format!("cmdline = \"{extra}\"\n"));
    }
    toml.push_str("\n[sha256]\n");
    if let Some((_, ko_sha)) = inp.kexec_staged {
        toml.push_str(&format!("kexec_module = \"{}\"\n", ko_sha.to_hex()));
    }
    toml.push_str(&format!(
        "kernel = \"{}\"\ndtb = \"{}\"\ninitramfs = \"{}\"\n",
        inp.zimage_sha.to_hex(),
        inp.dtb_sha.to_hex(),
        inp.initramfs_sha.to_hex()
    ));
    if let Some((_, _, s1_sha, _)) = inp.two_stage.stage1 {
        toml.push_str(&format!("stage1_bin = \"{}\"\n", s1_sha.to_hex()));
    }
    if let Some((_, _, ov_sha)) = inp.two_stage.stage2_overlay {
        toml.push_str(&format!("stage2_overlay = \"{}\"\n", ov_sha.to_hex()));
    }
    if let Some((_, _, si_sha)) = inp.two_stage.slot_initramfs {
        toml.push_str(&format!("slot_initramfs = \"{}\"\n", si_sha.to_hex()));
    }
    if let Some(rf_sha) = inp.rootfs_tar_sha256 {
        toml.push_str(&format!("rootfs_tar = \"{}\"\n", rf_sha.to_hex()));
    }
    toml.push_str(
        "\n[safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n",
    );
    toml
}

fn stage_install_tips(usb_dir: &Path, tips: &[String]) -> Result<Option<Digest>, PackError> {
    if tips.is_empty() {
        return Ok(None);
    }
    let boot_sub = usb_dir.join("boot");
    if let Ok(m) = fs::symlink_metadata(&boot_sub) {
        if m.file_type().is_symlink() || !m.file_type().is_dir() {
            return Err(PackError::Safety(format!(
                "{} must be a real non-symlink directory",
                boot_sub.display()
            )));
        }
    } else {
        fs::create_dir_all(&boot_sub)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", boot_sub.display())))?;
    }
    let mut tips_body = String::new();
    for tip in tips {
        tips_body.push_str(tip);
        tips_body.push('\n');
    }
    let tips_sha = sha256_bytes(tips_body.as_bytes());
    write_file_strict(&usb_dir.join(INSTALL_TIPS_REL_PATH), tips_body.as_bytes())?;
    Ok(Some(tips_sha))
}

fn write_manifest_and_sums(
    usb_dir: &Path,
    inp: &CmuBootTomlInputs<'_>,
) -> Result<mzd_boot_kexec::manifest::LiveUsbManifest, PackError> {
    let toml = render_cmu_boot_toml(inp);
    // Fail-closed round-trip verification via `mzd-boot-kexec`'s exact manifest parser!
    let parsed = parse_manifest(&toml).map_err(|e| {
        PackError::Integrity(format!(
            "generated cmu-boot.toml failed mzd-boot-kexec manifest verification: {e}"
        ))
    })?;
    let toml_sha = sha256_bytes(toml.as_bytes());
    write_file_strict(&usb_dir.join("cmu-boot.toml"), toml.as_bytes())?;

    let mut sum_entries = vec![
        ("zImage", inp.zimage_sha),
        (inp.dtb_name, inp.dtb_sha),
        (inp.initramfs_out_name, inp.initramfs_sha),
        ("cmu-boot.toml", toml_sha),
    ];
    if let Some((ref s1_name, _, s1_sha, _)) = inp.two_stage.stage1 {
        sum_entries.push((s1_name.as_str(), s1_sha));
    }
    if let Some((ref ov_name, _, ov_sha)) = inp.two_stage.stage2_overlay {
        sum_entries.push((ov_name.as_str(), ov_sha));
    }
    if let Some((ref si_name, _, si_sha)) = inp.two_stage.slot_initramfs {
        sum_entries.push((si_name.as_str(), si_sha));
    }
    if let Some((ko_name, ko_sha)) = inp.kexec_staged {
        sum_entries.push((ko_name, ko_sha));
    }
    if let Some(rf_sha) = inp.rootfs_tar_sha256 {
        sum_entries.push(("rootfs.tar", rf_sha));
    }
    if let Some(tips_sha) = stage_install_tips(usb_dir, &inp.guest.install_tips)? {
        sum_entries.push((INSTALL_TIPS_REL_PATH, tips_sha));
    }
    if inp.diag {
        write_file_strict(&usb_dir.join("MZD_DRIVE_DIAG"), &[])?;
        sum_entries.push(("MZD_DRIVE_DIAG", sha256_bytes(&[])));
    }
    write_sha256sums(usb_dir, &sum_entries)?;
    Ok(parsed)
}

/// Execute the full zero-kernel-compile guest pack pipeline with default options.
pub fn pack_guest(opts: &PackOptions) -> Result<PackReport, PackError> {
    pack_guest_with_extras(opts, &PackExtras::default())
}

fn load_guest_lock_and_base(
    opts: &PackOptions,
    extras: &PackExtras,
) -> Result<(Vec<u8>, GuestManifest, KitLock, ExtractedBase), PackError> {
    if opts.rootfs_dir.is_some() && opts.rootfs_tar.is_some() {
        return Err(PackError::Safety(
            "--rootfs-dir and --rootfs-tar are mutually exclusive".to_string(),
        ));
    }
    let guest_raw = read_regular_no_symlink(&opts.guest_manifest_path, 64 * 1024)?;
    let guest_text = std::str::from_utf8(&guest_raw)
        .map_err(|_| PackError::Integrity("mzd-guest.toml is not valid UTF-8".to_string()))?;
    let mut guest = parse_guest_manifest_with_options(guest_text, opts.allow_bench_cmdline)?;
    if let Some(ref ver) = extras.version_override {
        let trimmed = ver.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_VERSION_BYTES
            || !trimmed.is_ascii()
            || trimmed
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(PackError::Safety(format!(
                "invalid --version `{ver}` (expected 1..={MAX_VERSION_BYTES} non-whitespace ASCII)"
            )));
        }
        guest.version = Some(trimmed.to_string());
    }
    let lock_raw = read_regular_no_symlink(&opts.lock_path, 64 * 1024)?;
    let lock_text = std::str::from_utf8(&lock_raw)
        .map_err(|_| PackError::Integrity("mzd-kit.lock is not valid UTF-8".to_string()))?;
    let lock = parse_kit_lock(lock_text)?;

    let bundle_path = match &opts.base_bundle_override {
        Some(p) => p.clone(),
        None => opts
            .lock_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&lock.base_bundle),
    };
    let mut base = extract_and_verify_base(&bundle_path, &lock)?;
    if let Some(ref kpath) = extras.override_kernel {
        base.zimage = read_regular_no_symlink(kpath, 64 * 1024 * 1024)?;
    }
    if let Some(ref dpath) = extras.override_dtb {
        base.dtb = read_regular_no_symlink(dpath, 2 * 1024 * 1024)?;
    }
    Ok((guest_raw, guest, lock, base))
}

fn validate_mzd_pack_flags(opts: &PackOptions, extras: &PackExtras) -> Result<(), PackError> {
    if opts.rootfs_dir.is_some() || opts.rootfs_tar.is_some() {
        return Err(PackError::Safety(
            "--format mzd uses unified os/initramfs.cpio.zst and does not accept legacy --rootfs-dir/--rootfs-tar"
                .to_string(),
        ));
    }
    if extras.diag {
        return Err(PackError::Safety(
            "--diag writes USB-root MZD_DRIVE_DIAG and is only supported with --format live-usb"
                .to_string(),
        ));
    }
    if extras.out_zip.is_some() || extras.out_tar_zst.is_some() {
        return Err(PackError::Safety(
            "--format mzd already writes the single .mzd bundle to --out (omit --out-zip/--out-tar-zst)"
                .to_string(),
        ));
    }
    Ok(())
}

fn write_live_usb_outputs(
    opts: &PackOptions,
    extras: &PackExtras,
    guest: &GuestManifest,
    base: &ExtractedBase,
    final_initramfs: &[u8],
    validated: &ValidatedTwoStage,
) -> Result<(Option<u64>, Option<Digest>, LiveUsbManifest), PackError> {
    let usb_dir = &opts.out_dir;
    fs::create_dir_all(usb_dir)
        .map_err(|e| PackError::Io(format!("mkdir {}: {e}", usb_dir.display())))?;
    let zimage_sha = sha256_bytes(&base.zimage);
    let dtb_sha = sha256_bytes(&base.dtb);
    let initramfs_sha = sha256_bytes(final_initramfs);
    let initramfs_out_name = format!("guest-{}", base.initramfs_name);
    write_file_strict(&usb_dir.join("zImage"), &base.zimage)?;
    write_file_strict(&usb_dir.join(&base.dtb_name), &base.dtb)?;
    write_file_strict(&usb_dir.join(&initramfs_out_name), final_initramfs)?;
    let kexec_staged = if let Some((ref ko_name, ref ko_bytes)) = base.kexec_ko {
        write_file_strict(&usb_dir.join(ko_name), ko_bytes)?;
        Some((ko_name.as_str(), sha256_bytes(ko_bytes)))
    } else {
        None
    };
    stage_two_stage_and_slot_files(usb_dir, validated)?;
    let (rf_bytes, rf_sha) = stage_rootfs_tar(usb_dir, opts)?;
    let parsed = write_manifest_and_sums(
        usb_dir,
        &CmuBootTomlInputs {
            guest,
            dtb_name: &base.dtb_name,
            initramfs_out_name: &initramfs_out_name,
            zimage_sha,
            dtb_sha,
            initramfs_sha,
            kexec_staged,
            two_stage: validated,
            rootfs_tar_sha256: rf_sha,
            diag: extras.diag,
        },
    )?;
    if let Some(ref zip_path) = extras.out_zip {
        write_dir_to_zip(usb_dir, zip_path)?;
    }
    if let Some(ref tar_path) = extras.out_tar_zst {
        let level = if extras.fast { 3 } else { 19 };
        write_dir_to_tar_zst(usb_dir, tar_path, level)?;
    }
    Ok((rf_bytes, rf_sha, parsed))
}

/// Execute the single-pass guest pack pipeline with optional archive outputs and dev overrides.
pub fn pack_guest_with_extras(
    opts: &PackOptions,
    extras: &PackExtras,
) -> Result<PackReport, PackError> {
    let t0 = Instant::now();
    if opts.format == OutputFormat::Mzd {
        validate_mzd_pack_flags(opts, extras)?;
    }
    let (guest_raw, guest, lock, base) = load_guest_lock_and_base(opts, extras)?;

    let cargo_deps = discover_cargo_sdk_deps(&opts.guest_dir);
    let compat_warnings = check_compatibility(&CompatCheckInput {
        tool_version: tool_semver(),
        guest: Some(&guest),
        lock: Some(&lock),
        base_meta: Some(&base.base_meta),
        cargo_deps: (!cargo_deps.is_empty()).then_some(&cargo_deps),
    });
    let (layers_applied, layers_cpio) = build_layers_overlay_cpio(opts, &guest, &lock)?;
    let overlay_cpio = build_guest_overlay_cpio_with_binary(
        &opts.guest_dir,
        &guest,
        &guest_raw,
        opts.binary_override.as_deref(),
        opts.allow_host_binary,
    )?;
    let guest_overlay_cpio_bytes = overlay_cpio.len();
    let mut combined_overlay = if layers_cpio.is_empty() {
        overlay_cpio
    } else {
        append_overlay_to_initramfs(&layers_cpio, &overlay_cpio)
    };
    let dev_cpio = build_dev_override_cpio(extras, opts.allow_host_binary)?;
    if !dev_cpio.is_empty() {
        combined_overlay = append_overlay_to_initramfs(&combined_overlay, &dev_cpio);
    }
    let two_stage_raw = resolve_two_stage_raw(opts, &base)?;
    let validated = validate_two_stage_and_slot_payloads(opts, &base, two_stage_raw)?;
    let final_initramfs =
        append_compressed_overlay_with_speed(&base.initramfs, &combined_overlay, extras.fast)?;

    let (live_usb_dir, mzd_bundle, rootfs_tar_bytes, rootfs_tar_sha256, parsed) = if opts.format
        == OutputFormat::Mzd
    {
        let parsed = write_mzd_bundle(&opts.out_dir, &guest, &base, &final_initramfs, &validated)?;
        (None, Some(opts.out_dir.clone()), None, None, parsed)
    } else {
        let (rf_bytes, rf_sha, parsed) =
            write_live_usb_outputs(opts, extras, &guest, &base, &final_initramfs, &validated)?;
        (Some(opts.out_dir.clone()), None, rf_bytes, rf_sha, parsed)
    };

    Ok(PackReport {
        guest_id: guest.id,
        kit_version: lock.kit_version,
        profile: lock.profile,
        format: opts.format,
        layers_applied,
        layer_overlay_cpio_bytes: layers_cpio.len(),
        guest_overlay_cpio_bytes,
        final_initramfs_bytes: final_initramfs.len(),
        stage1_bin_bytes: validated.stage1.as_ref().map(|(_, b, _, _)| b.len()),
        stage1_version: validated.stage1.as_ref().map(|(_, _, _, v)| v.clone()),
        stage2_overlay_bytes: validated.stage2_overlay.as_ref().map(|(_, b, _)| b.len()),
        slot_initramfs_bytes: validated.slot_initramfs.as_ref().map(|(_, b, _)| b.len()),
        zimage_bytes: base.zimage.len(),
        dtb_bytes: base.dtb.len(),
        rootfs_tar_bytes,
        rootfs_tar_sha256,
        elapsed: t0.elapsed(),
        live_usb_dir,
        mzd_bundle,
        verified_manifest: Some(parsed),
        compat_warnings,
    })
}
