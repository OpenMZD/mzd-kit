// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-file `.mzd` OS bundle guest packing pipeline (`pack_guest`).

use crate::archive::write_entries_to_zip;
use crate::base::{ExtractedBase, extract_and_verify_base};
use crate::compat::{CompatCheckInput, check_compatibility, discover_cargo_sdk_deps, tool_semver};
use crate::manifest::{GuestManifest, KitLock, parse_guest_manifest_with_options, parse_kit_lock};
use crate::overlay::{
    append_compressed_overlay_with_speed, append_overlay_to_initramfs,
    build_guest_overlay_cpio_with_binary, build_layers_overlay_cpio,
};
use crate::{
    MAX_GUEST_OVERLAY_BYTES, MAX_SLOT_INITRAMFS_BYTES, MAX_STAGE2_OVERLAY_BYTES, PackError,
    PackOptions, PackReport, is_valid_arm32_elf, read_regular_no_symlink, sha256_bytes,
};
use mzd_boot_kexec::kexec::BUNDLE_README_TEXT;
use mzd_boot_kexec::manifest::{
    BUNDLE_MANIFEST_FILENAME, BUNDLE_README_FILENAME, BootManifest, EscapeHatch, KexecMode,
    MANIFEST_SCHEMA_V2, MAX_VERSION_BYTES, SafeRelPath, SafetyPolicy, Sha256Manifest,
    parse_bundle_manifest,
};
use mzd_boot_kexec::sha256::Digest;
use mzd_boot_layout::SlotInitramfsFormat;
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::cpio::{CPIO_MODE_REG_EXEC, CpioEntry, build_newc_archive};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Optional local dev and Layer-1 overrides for `pack_guest_with_extras`.
#[derive(Debug, Clone, Default)]
pub struct PackExtras {
    pub version_override: Option<String>,
    pub fast: bool,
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

struct ResolvedBootPayloadsRaw {
    stage1: Option<Vec<u8>>,
    stage2_overlay: Option<Vec<u8>>,
}

fn is_unified_installable_initramfs(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
        || bytes.starts_with(b"070701")
        || bytes.starts_with(b"070702")
}

/// Resolve and pre-validate optional Bootloader / Recovery payloads BEFORE writing `out_bundle`.
fn resolve_boot_payloads_raw(
    opts: &PackOptions,
    base: &ExtractedBase,
) -> Result<ResolvedBootPayloadsRaw, PackError> {
    if opts.stage1_bin.is_some() != opts.stage2_overlay.is_some()
        && (base.stage1_bin.is_none() || base.stage2_overlay.is_none())
    {
        return Err(PackError::Safety(
            "--stage1-bin and --stage2-overlay must be supplied together".to_string(),
        ));
    }

    let stage1 = if let Some(ref s1_path) = opts.stage1_bin {
        Some(read_regular_no_symlink(s1_path, MZD1_MAX_BYTES)?)
    } else {
        base.stage1_bin.as_ref().map(|(_, b)| b.clone())
    };
    let stage2_overlay = if let Some(ref ov_path) = opts.stage2_overlay {
        Some(read_regular_no_symlink(ov_path, MAX_STAGE2_OVERLAY_BYTES)?)
    } else {
        base.stage2_overlay.as_ref().map(|(_, b)| b.clone())
    };
    if stage1.is_some() != stage2_overlay.is_some() {
        return Err(PackError::Safety(
            "stage1_bin and stage2_overlay must be supplied together (cannot pack only one half of bootloader/recovery)".to_string(),
        ));
    }
    if (stage1.is_some() || stage2_overlay.is_some())
        && !opts.allow_live_only_no_rootfs
        && !is_unified_installable_initramfs(&base.initramfs)
    {
        return Err(PackError::Safety(
            "installable .mzd bundle requires a zstd (.cpio.zst) or newc CPIO base initramfs (pass --live-only-no-rootfs to opt out for live-only bundles)".to_string(),
        ));
    }

    Ok(ResolvedBootPayloadsRaw {
        stage1,
        stage2_overlay,
    })
}

struct ValidatedBootPayloads {
    stage1: Option<(Vec<u8>, Digest, String)>,
    stage2_overlay: Option<(Vec<u8>, Digest)>,
    slot_initramfs: Option<(Vec<u8>, Digest)>,
}

fn validate_boot_payloads(
    opts: &PackOptions,
    base: &ExtractedBase,
    raw: ResolvedBootPayloadsRaw,
) -> Result<ValidatedBootPayloads, PackError> {
    let stage1 = if let Some(bytes) = raw.stage1 {
        let hdr = parse_and_verify_mzd1(&bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
        let digest = sha256_bytes(&bytes);
        Some((bytes, digest, hdr.semver_string()))
    } else {
        None
    };

    let stage2_overlay = if let Some(bytes) = raw.stage2_overlay {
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
        Some((bytes, digest))
    } else {
        None
    };

    let slot_ir_raw = if let Some(ref si_path) = opts.slot_initramfs {
        Some(read_regular_no_symlink(si_path, MAX_SLOT_INITRAMFS_BYTES)?)
    } else {
        base.slot_initramfs.as_ref().map(|(_, b)| b.clone())
    };

    let slot_initramfs = if let Some(bytes) = slot_ir_raw {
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
        Some((bytes, digest))
    } else {
        None
    };

    Ok(ValidatedBootPayloads {
        stage1,
        stage2_overlay,
        slot_initramfs,
    })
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
    validated: &ValidatedBootPayloads,
) -> Result<BootManifest, PackError> {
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
        .map(|(bytes, dig, ver)| ("boot/loader.bin", bytes.as_slice(), *dig, ver.clone()));
    let recovery_entry = validated.stage2_overlay.as_ref().map(|(bytes, dig)| {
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
        .map(|(bytes, dig)| {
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

/// Execute the single-pass `.mzd` guest pack pipeline with optional dev overrides.
pub fn pack_guest_with_extras(
    opts: &PackOptions,
    extras: &PackExtras,
) -> Result<PackReport, PackError> {
    let t0 = Instant::now();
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
    let boot_raw = resolve_boot_payloads_raw(opts, &base)?;
    let validated = validate_boot_payloads(opts, &base, boot_raw)?;
    let final_initramfs =
        append_compressed_overlay_with_speed(&base.initramfs, &combined_overlay, extras.fast)?;

    let verified_manifest = write_mzd_bundle(
        &opts.out_bundle,
        &guest,
        &base,
        &final_initramfs,
        &validated,
    )?;

    Ok(PackReport {
        guest_id: guest.id,
        kit_version: lock.kit_version,
        profile: lock.profile,
        layers_applied,
        layer_overlay_cpio_bytes: layers_cpio.len(),
        guest_overlay_cpio_bytes,
        final_initramfs_bytes: final_initramfs.len(),
        stage1_bin_bytes: validated.stage1.as_ref().map(|(b, _, _)| b.len()),
        stage1_version: validated.stage1.as_ref().map(|(_, _, v)| v.clone()),
        stage2_overlay_bytes: validated.stage2_overlay.as_ref().map(|(b, _)| b.len()),
        slot_initramfs_bytes: validated.slot_initramfs.as_ref().map(|(b, _)| b.len()),
        zimage_bytes: base.zimage.len(),
        dtb_bytes: base.dtb.len(),
        elapsed: t0.elapsed(),
        mzd_bundle: opts.out_bundle.clone(),
        verified_manifest,
        compat_warnings,
    })
}
