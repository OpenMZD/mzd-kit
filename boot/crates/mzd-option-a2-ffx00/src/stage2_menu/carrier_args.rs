// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure Boot Menu / Recovery `mzd-carrier` CLI argument builders and Stock cmdline sanitization.

use std::path::Path;

/// Pure helper selecting the active OS data block device on Stock `3.0.35` (`mmcblk0p4`).
pub fn select_stage2_os_data_dev(p4_exists: bool) -> Option<&'static str> {
    if p4_exists {
        Some("/dev/mmcblk0p4")
    } else {
        None
    }
}

/// Build the `mzd-carrier boot` CLI argument list for Live-USB `Try Once` directly from a
/// single-file `.mzd` OS bundle (zero flash writes, `mzd_boot.live_usb=1`, FMVSS 111 Reverse
/// interlock intact).
pub fn build_stage2_try_usb_args(bundle_path: &Path, extra_cmdline: Option<&str>) -> Vec<String> {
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
        "--bundle".to_string(),
        bundle_path.to_string_lossy().to_string(),
        "--extra-cmdline".to_string(),
        cmdline,
        "--no-bootloop-track".to_string(),
    ]
}

/// Mandatory Stock `3.0.35` `ATAG_CMDLINE` source for [`build_stage2_boot_stock_args`], ensuring
/// at compile time that Recovery never boots Stock Mazda Connect with an empty `ATAG_CMDLINE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockCmdlineSource<'a> {
    File(&'a Path),
    Inline(&'a str),
}

/// Sanitize the currently running Stock `3.0.35` `/proc/cmdline` as a fallback `ATAG_CMDLINE`
/// when `p3:/mzd-boot/factory/stock-cmdline` is absent: strips Recovery / PID-1 / bench tokens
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
/// Stock Mazda Connect from verified Recovery factory backups (`p3:/mzd-boot/factory/`), always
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
