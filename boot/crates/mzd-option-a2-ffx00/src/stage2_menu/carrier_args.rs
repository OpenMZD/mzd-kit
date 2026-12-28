// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure Stage 2 `mzd-carrier` CLI argument builders, Stock cmdline sanitization, and USB bundle
//! rootfs resolution helpers.

use mzd_boot_menu::state::UsbBundleInfo;
use std::fs;
use std::path::{Path, PathBuf};

/// Pure helper selecting the active Two-Stage OS data block device on Stock `3.0.35`
/// (strictly `mmcblk0p4`; legacy 3-partition `p3`-as-OS-data is retired).
pub fn select_stage2_os_data_dev(p4_exists: bool) -> Option<&'static str> {
    if p4_exists {
        Some("/dev/mmcblk0p4")
    } else {
        None
    }
}

/// Build the `mzd-carrier boot` CLI argument list for Live-USB `Try <OS>` (uses the bundle's
/// own SHA-256-verified `kexec_module` from `cmu-boot.toml`, zero flash writes, `MzdFlags::LIVE_USB`
/// enabled, FMVSS 111 Reverse check intact).
pub fn build_stage2_try_usb_args(bundle_dir: &Path, extra_cmdline: Option<&str>) -> Vec<String> {
    let mut cmdline = String::from("mzd_boot.live_usb=1");
    if let Some(extra) = extra_cmdline {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            cmdline.push(' ');
            cmdline.push_str(trimmed);
        }
    }
    vec![
        "boot".to_string(),
        "--boot-dir".to_string(),
        bundle_dir.to_string_lossy().to_string(),
        "--extra-cmdline".to_string(),
        cmdline,
        "--no-bootloop-track".to_string(),
    ]
}

/// Build the `mzd-carrier boot` CLI argument list for booting an installed OS slot from Stage 2
/// (uses the slot's own verified `cmu-boot.toml` `kexec_module` and skips `cmu-boot.state`
/// writes because Stage 2 `BootControlStore` owns boot-attempt tracking).
pub fn build_stage2_boot_installed_args(
    boot_dir: &Path,
    extra_cmdline: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "boot".to_string(),
        "--boot-dir".to_string(),
        boot_dir.to_string_lossy().to_string(),
        "--no-bootloop-track".to_string(),
    ];
    if let Some(extra) = extra_cmdline {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            args.push("--extra-cmdline".to_string());
            args.push(trimmed.to_string());
        }
    }
    args
}

/// Mandatory Stock `3.0.35` `ATAG_CMDLINE` source for [`build_stage2_boot_stock_args`], ensuring
/// at compile time that Stage 2 never boots Stock Mazda Connect with an empty `ATAG_CMDLINE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockCmdlineSource<'a> {
    File(&'a Path),
    Inline(&'a str),
}

/// Sanitize the currently running Stock `3.0.35` `/proc/cmdline` as a fallback `ATAG_CMDLINE`
/// when `p3:/mzd-boot/factory/stock-cmdline` is absent: strips Stage 2 / PID-1 / bench tokens
/// (`rdinit=*`, `usbcore.authorized_default=*`, `mzd_boot.*`, `mzd.bench=*`, `gl_fh.*`) while
/// preserving Mazda's factory `console=`, `video=mxcfb0:...`, `gpumem`, `dmfc=3`, etc.
pub fn sanitize_stock_cmdline_fallback(raw_proc_cmdline: &str) -> Option<String> {
    let kept: Vec<&str> = raw_proc_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.is_empty()
                && tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
                && !tok.starts_with("rdinit=")
                && !tok.starts_with("usbcore.authorized_default=")
                && !tok.starts_with("mzd_boot.")
                && !tok.starts_with("mzd.bench=")
                && !tok.starts_with("gl_fh.")
        })
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(" "))
    }
}

/// Build the `mzd-carrier wdog-reset` CLI argument list for triggering an instant `< 100 ms`
/// i.MX6Q `WDOG1` warm reset (`WDOG1_WCR @ 0x020bc000 = 0x0004`) via the isolated Layer-0
/// `/dev/mem` boundary in `mzd-carrier`.
pub fn build_stage2_wdog_reset_args() -> Vec<String> {
    vec![
        "wdog-reset".to_string(),
        "--confirm-wdog1-warm-reset".to_string(),
    ]
}

/// Build the `mzd-carrier kexec-stock --via-kexec-module` CLI argument list for booting factory
/// Stock Mazda Connect from verified Stage 2 factory backups (`p3:/mzd-boot/factory/`), always
/// supplying Stock's `ATAG_CMDLINE` (`--cmdline-file` or sanitized `--cmdline`).
pub fn build_stage2_boot_stock_args(
    stock_zimage: &Path,
    stock_initrd: &Path,
    kexec_module: &Path,
    cmdline: StockCmdlineSource<'_>,
) -> Vec<String> {
    let mut args = vec![
        "kexec-stock".to_string(),
        "--zimage".to_string(),
        stock_zimage.to_string_lossy().to_string(),
        "--initrd".to_string(),
        stock_initrd.to_string_lossy().to_string(),
        "--via-kexec-module".to_string(),
        kexec_module.to_string_lossy().to_string(),
    ];
    match cmdline {
        StockCmdlineSource::File(path) => {
            args.push("--cmdline-file".to_string());
            args.push(path.to_string_lossy().to_string());
        }
        StockCmdlineSource::Inline(raw) => {
            args.push("--cmdline".to_string());
            args.push(raw.to_string());
        }
    }
    args
}

/// Resolve an OS USB bundle's rootfs payload (`rootfs.tar` or `rootfs/` directory, rejecting
/// symlinks), checking `bundle_root`, its parent mount root when `bundle_root` ends with `boot/`
/// (standard `<usb>/boot/cmu-boot.toml` + `<usb>/rootfs.tar` layout), `bundle_root/boot/`, and an
/// optional secondary mount root fallback.
pub fn resolve_bundle_rootfs_source(
    bundle_root: &Path,
    bundle: &UsbBundleInfo,
    extra_fallback_root: Option<&Path>,
) -> Result<crate::path_a::RootfsSource, String> {
    let mut candidates: Vec<PathBuf> = vec![bundle_root.to_path_buf()];
    if bundle_root.file_name().and_then(|n| n.to_str()) == Some("boot")
        && let Some(parent) = bundle_root.parent()
        && !parent.as_os_str().is_empty()
    {
        candidates.push(parent.to_path_buf());
    }
    candidates.push(bundle_root.join("boot"));
    if let Some(extra) = extra_fallback_root {
        if !candidates.iter().any(|c| c == extra) {
            candidates.push(extra.to_path_buf());
        }
        let extra_boot = extra.join("boot");
        if !candidates.iter().any(|c| c == &extra_boot) {
            candidates.push(extra_boot);
        }
    }

    for dir in &candidates {
        let tar_cand = dir.join("rootfs.tar");
        if let Ok(m) = fs::symlink_metadata(&tar_cand)
            && !m.file_type().is_symlink()
            && m.file_type().is_file()
        {
            let sha = bundle
                .rootfs_tar_sha256
                .as_deref()
                .map(crate::sha256::Digest::from_hex)
                .transpose()
                .map_err(|e| format!("invalid rootfs.tar SHA-256: {e}"))?;
            return Ok(crate::path_a::RootfsSource::TarFile {
                path: tar_cand,
                expected_sha256: sha,
            });
        }
        let dir_cand = dir.join("rootfs");
        if let Ok(m) = fs::symlink_metadata(&dir_cand)
            && !m.file_type().is_symlink()
            && m.file_type().is_dir()
        {
            return Ok(crate::path_a::RootfsSource::Directory(dir_cand));
        }
    }
    Err(format!(
        "USB bundle {} missing rootfs.tar or rootfs/ directory",
        bundle_root.display()
    ))
}
