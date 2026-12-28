// SPDX-License-Identifier: GPL-3.0-or-later
//! Live-USB & Two-Stage guest packing pipeline (`pack_guest`).

use crate::base::{ExtractedBase, extract_and_verify_base};
use crate::compat::{CompatCheckInput, check_compatibility, discover_cargo_sdk_deps, tool_semver};
use crate::manifest::{GuestManifest, parse_guest_manifest_with_options, parse_kit_lock};
use crate::overlay::{
    append_overlay_to_initramfs, build_guest_overlay_cpio_with_binary, build_layers_overlay_cpio,
};
use crate::{
    INSTALL_TIPS_REL_PATH, MAX_SLOT_INITRAMFS_BYTES, MAX_STAGE2_OVERLAY_BYTES, PackError,
    PackOptions, PackReport, read_regular_no_symlink, sha256_bytes, stream_copy_regular_hashed,
    write_file_strict, write_sha256sums,
};
use mzd_boot_kexec::manifest::parse_manifest;
use mzd_boot_kexec::sha256::Digest;
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::tar_stream::{
    TarTreePolicy, archive_dir_to_tar_with_policy, validate_tar_file_header,
};
use std::fs;
use std::path::Path;
use std::time::Instant;

struct ResolvedTwoStageRaw {
    stage1: Option<(String, Vec<u8>)>,
    stage2_overlay: Option<(String, Vec<u8>)>,
}

struct StagedTwoStage {
    stage1: Option<(String, Digest)>,
    stage1_bin_bytes: Option<usize>,
    stage1_version: Option<String>,
    stage2_overlay: Option<(String, Digest)>,
    stage2_overlay_bytes: Option<usize>,
    slot_initramfs: Option<(String, Digest)>,
    slot_initramfs_bytes: Option<usize>,
}

/// Resolve and pre-validate optional Two-Stage (`#37 + #38`) payloads BEFORE touching `opts.out_dir`
/// so missing pairing or missing `rootfs.tar` fails closed without writing partial files.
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
    {
        return Err(PackError::Safety(
            "Two-Stage bundle requires --rootfs-dir or --rootfs-tar so Mazda Boot install/update can extract rootfs.tar (pass --live-only-no-rootfs to opt out for live-only bundles)".to_string(),
        ));
    }

    Ok(ResolvedTwoStageRaw {
        stage1,
        stage2_overlay,
    })
}

fn stage_two_stage_and_slot_files(
    usb_dir: &Path,
    opts: &PackOptions,
    base: &ExtractedBase,
    raw: ResolvedTwoStageRaw,
) -> Result<StagedTwoStage, PackError> {
    let mut stage1_bin_bytes = None;
    let mut stage1_version = None;
    let stage1 = if let Some((name, bytes)) = raw.stage1 {
        let hdr = parse_and_verify_mzd1(&bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
        let digest = sha256_bytes(&bytes);
        write_file_strict(&usb_dir.join(&name), &bytes)?;
        stage1_bin_bytes = Some(bytes.len());
        stage1_version = Some(hdr.semver_string());
        Some((name, digest))
    } else {
        None
    };

    let mut stage2_overlay_bytes = None;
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
        write_file_strict(&usb_dir.join(&name), &bytes)?;
        stage2_overlay_bytes = Some(bytes.len());
        Some((name, digest))
    } else {
        None
    };

    let slot_ir_raw: Option<(String, Vec<u8>)> = if let Some(ref si_path) = opts.slot_initramfs {
        let bytes = read_regular_no_symlink(si_path, MAX_SLOT_INITRAMFS_BYTES)?;
        let out_name = mzd_boot_layout::SlotInitramfsFormat::classify_magic(&bytes)
            .map(mzd_boot_layout::SlotInitramfsFormat::usb_stick_filename)
            .unwrap_or("slot-initramfs.cpio")
            .to_string();
        Some((out_name, bytes))
    } else {
        base.slot_initramfs.clone()
    };

    let mut slot_initramfs_bytes = None;
    let slot_initramfs = if let Some((name, bytes)) = slot_ir_raw {
        if bytes.len() < 16 || bytes.len() > MAX_SLOT_INITRAMFS_BYTES {
            return Err(PackError::Safety(format!(
                "slot_initramfs size {} outside [16, {MAX_SLOT_INITRAMFS_BYTES}]",
                bytes.len()
            )));
        }
        if mzd_boot_layout::SlotInitramfsFormat::classify_magic(&bytes).is_none() {
            return Err(PackError::Safety(
                "slot_initramfs must be an lz4-legacy/zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                    .to_string(),
            ));
        }
        let digest = sha256_bytes(&bytes);
        write_file_strict(&usb_dir.join(&name), &bytes)?;
        slot_initramfs_bytes = Some(bytes.len());
        Some((name, digest))
    } else {
        None
    };

    Ok(StagedTwoStage {
        stage1,
        stage1_bin_bytes,
        stage1_version,
        stage2_overlay,
        stage2_overlay_bytes,
        slot_initramfs,
        slot_initramfs_bytes,
    })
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
    two_stage: &'a StagedTwoStage,
    rootfs_tar_sha256: Option<Digest>,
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
        if !v.is_empty() && v.is_ascii() && v.len() <= 24 {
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
    if let Some((ref s1_name, _)) = inp.two_stage.stage1 {
        toml.push_str(&format!("stage1_bin = \"{s1_name}\"\n"));
    }
    if let Some((ref ov_name, _)) = inp.two_stage.stage2_overlay {
        toml.push_str(&format!("stage2_overlay = \"{ov_name}\"\n"));
    }
    if let Some((ref si_name, _)) = inp.two_stage.slot_initramfs {
        toml.push_str(&format!("slot_initramfs = \"{si_name}\"\n"));
    }
    if let Some(ref s1_ver) = inp.two_stage.stage1_version {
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
    if let Some((_, s1_sha)) = inp.two_stage.stage1 {
        toml.push_str(&format!("stage1_bin = \"{}\"\n", s1_sha.to_hex()));
    }
    if let Some((_, ov_sha)) = inp.two_stage.stage2_overlay {
        toml.push_str(&format!("stage2_overlay = \"{}\"\n", ov_sha.to_hex()));
    }
    if let Some((_, si_sha)) = inp.two_stage.slot_initramfs {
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
    if let Some((ref s1_name, s1_sha)) = inp.two_stage.stage1 {
        sum_entries.push((s1_name.as_str(), s1_sha));
    }
    if let Some((ref ov_name, ov_sha)) = inp.two_stage.stage2_overlay {
        sum_entries.push((ov_name.as_str(), ov_sha));
    }
    if let Some((ref si_name, si_sha)) = inp.two_stage.slot_initramfs {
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
    write_sha256sums(usb_dir, &sum_entries)?;
    Ok(parsed)
}

/// Execute the full zero-kernel-compile guest pack pipeline.
pub fn pack_guest(opts: &PackOptions) -> Result<PackReport, PackError> {
    let t0 = Instant::now();
    if opts.rootfs_dir.is_some() && opts.rootfs_tar.is_some() {
        return Err(PackError::Safety(
            "--rootfs-dir and --rootfs-tar are mutually exclusive".to_string(),
        ));
    }
    let guest_raw = read_regular_no_symlink(&opts.guest_manifest_path, 64 * 1024)?;
    let guest_text = std::str::from_utf8(&guest_raw)
        .map_err(|_| PackError::Integrity("mzd-guest.toml is not valid UTF-8".to_string()))?;
    let guest = parse_guest_manifest_with_options(guest_text, opts.allow_bench_cmdline)?;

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
    let base = extract_and_verify_base(&bundle_path, &lock)?;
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
    let final_initramfs = if layers_cpio.is_empty() {
        append_overlay_to_initramfs(&base.initramfs, &overlay_cpio)
    } else {
        let with_layers = append_overlay_to_initramfs(&base.initramfs, &layers_cpio);
        append_overlay_to_initramfs(&with_layers, &overlay_cpio)
    };

    let two_stage_raw = resolve_two_stage_raw(opts, &base)?;

    let usb_dir = opts.out_dir.clone();
    fs::create_dir_all(&usb_dir)
        .map_err(|e| PackError::Io(format!("mkdir {}: {e}", usb_dir.display())))?;

    let zimage_sha = sha256_bytes(&base.zimage);
    let dtb_sha = sha256_bytes(&base.dtb);
    let initramfs_sha = sha256_bytes(&final_initramfs);
    let initramfs_out_name = format!("guest-{}", base.initramfs_name);
    write_file_strict(&usb_dir.join("zImage"), &base.zimage)?;
    write_file_strict(&usb_dir.join(&base.dtb_name), &base.dtb)?;
    write_file_strict(&usb_dir.join(&initramfs_out_name), &final_initramfs)?;

    let kexec_staged = if let Some((ref ko_name, ref ko_bytes)) = base.kexec_ko {
        write_file_strict(&usb_dir.join(ko_name), ko_bytes)?;
        Some((ko_name.as_str(), sha256_bytes(ko_bytes)))
    } else {
        None
    };

    let two_stage = stage_two_stage_and_slot_files(&usb_dir, opts, &base, two_stage_raw)?;
    let (rootfs_tar_bytes, rootfs_tar_sha256) = stage_rootfs_tar(&usb_dir, opts)?;
    let parsed = write_manifest_and_sums(
        &usb_dir,
        &CmuBootTomlInputs {
            guest: &guest,
            dtb_name: &base.dtb_name,
            initramfs_out_name: &initramfs_out_name,
            zimage_sha,
            dtb_sha,
            initramfs_sha,
            kexec_staged,
            two_stage: &two_stage,
            rootfs_tar_sha256,
        },
    )?;

    Ok(PackReport {
        guest_id: guest.id,
        kit_version: lock.kit_version,
        profile: lock.profile,
        format: opts.format,
        layers_applied,
        layer_overlay_cpio_bytes: layers_cpio.len(),
        guest_overlay_cpio_bytes: overlay_cpio.len(),
        final_initramfs_bytes: final_initramfs.len(),
        stage1_bin_bytes: two_stage.stage1_bin_bytes,
        stage1_version: two_stage.stage1_version,
        stage2_overlay_bytes: two_stage.stage2_overlay_bytes,
        slot_initramfs_bytes: two_stage.slot_initramfs_bytes,
        zimage_bytes: base.zimage.len(),
        dtb_bytes: base.dtb.len(),
        rootfs_tar_bytes,
        rootfs_tar_sha256,
        elapsed: t0.elapsed(),
        live_usb_dir: Some(usb_dir),
        verified_manifest: Some(parsed),
        compat_warnings,
    })
}
