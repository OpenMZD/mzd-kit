// SPDX-License-Identifier: GPL-3.0-or-later
//! Fast USB Live-CD Dev Boot override workflow and FMVSS 111 Reverse interlock.

#![forbid(unsafe_code)]

use super::mzd_bundle::MzdBundleReader;
use super::planner::plan_linux_kexec;
use super::{
    execute_kexec_plan, KexecError, KexecTransport, LiveUsbOptions, LiveUsbOutcome,
    LIVE_USB_CMDLINE_GUARD, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES, PHYS_LINUX_INITRD,
};
use crate::fdt::patch_fdt_chosen;
use crate::manifest::BootManifest;
use crate::sha256::Sha256;
use crate::toob::read_virtual_file_bounded;
use crate::zimage::{splice_zimage_with_dtb, MAX_ZIMAGE_BYTES};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Check whether a `/proc/cmdline` string contains an exact whitespace-separated token.
pub fn cmdline_has_token(cmdline: &str, token: &str) -> bool {
    cmdline.split_whitespace().any(|t| t == token)
}

/// Parse a GPIO value (`"0"` / `"1"`) with configured polarity (`active_low`).
pub fn parse_gpio_value(raw: &str, active_low: bool) -> Result<bool, KexecError> {
    match raw.trim() {
        "0" => Ok(active_low),
        "1" => Ok(!active_low),
        other => Err(KexecError::InvalidInput(format!(
            "unexpected GPIO value {other:?} (expected '0' or '1')"
        ))),
    }
}

/// Probe Reverse gear state (FMVSS 111 interlock).
pub fn probe_reverse_engaged(
    explicit_gpio_path: Option<&Path>,
    explicit_active_low: Option<bool>,
) -> Result<bool, KexecError> {
    if let Some(path) = explicit_gpio_path {
        return read_gpio_with_polarity(path, explicit_active_low, false);
    }

    // 1. Optional runtime state file published by userspace (active-HIGH, fail-closed on garbage).
    let run_rev = Path::new("/run/mzd-boot/reverse-active");
    if run_rev.exists() {
        let raw = read_virtual_file_bounded(run_rev, 64)
            .map_err(|e| KexecError::Io(format!("read {}: {e}", run_rev.display())))?;
        let s = std::str::from_utf8(&raw).map_err(|e| {
            KexecError::InvalidInput(format!("non-UTF-8 {}: {e}", run_rev.display()))
        })?;
        return match s.trim() {
            "1" | "true" | "TRUE" | "on" | "ON" => Ok(true),
            "0" | "false" | "FALSE" | "off" | "OFF" => Ok(false),
            other => Err(KexecError::InvalidInput(format!(
                "unexpected Reverse state {other:?} in {}",
                run_rev.display()
            ))),
        };
    }

    // 2. Stock / Linux sysfs Reverse GPIO nodes (auto-detect sibling active_low!).
    for (candidate, default_active_low) in [
        ("/sys/class/gpio/Reverse/value", true),
        ("/sys/class/gpio/gpio43/value", false),
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return read_gpio_with_polarity(p, explicit_active_low, default_active_low);
        }
    }
    Ok(false)
}

fn read_gpio_with_polarity(
    value_path: &Path,
    explicit_active_low: Option<bool>,
    default_active_low: bool,
) -> Result<bool, KexecError> {
    let raw_bytes = read_virtual_file_bounded(value_path, 64)
        .map_err(|e| KexecError::Io(format!("read Reverse GPIO {}: {e}", value_path.display())))?;
    let raw = std::str::from_utf8(&raw_bytes).map_err(|e| {
        KexecError::InvalidInput(format!(
            "non-UTF-8 Reverse GPIO {}: {e}",
            value_path.display()
        ))
    })?;

    let active_low = match explicit_active_low {
        Some(v) => v,
        None => match value_path.parent().map(|d| d.join("active_low")) {
            Some(al_path) => match fs::symlink_metadata(&al_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_active_low,
                Err(e) => {
                    return Err(KexecError::Io(format!(
                        "lstat sibling active_low {}: {e}",
                        al_path.display()
                    )));
                }
                Ok(_) => {
                    let b = read_virtual_file_bounded(&al_path, 32).map_err(|e| {
                        KexecError::Io(format!(
                            "read sibling active_low {}: {e}",
                            al_path.display()
                        ))
                    })?;
                    let s = std::str::from_utf8(&b).map_err(|e| {
                        KexecError::InvalidInput(format!(
                            "non-UTF-8 sibling active_low {}: {e}",
                            al_path.display()
                        ))
                    })?;
                    match s.trim() {
                        "1" => true,
                        "0" => false,
                        other => {
                            return Err(KexecError::InvalidInput(format!(
                                "unexpected sibling active_low {other:?} in {} (expected '0' or '1')",
                                al_path.display()
                            )));
                        }
                    }
                }
            },
            None => default_active_low,
        },
    };
    parse_gpio_value(raw, active_low)
}

struct VerifiedUsbPayload {
    manifest: BootManifest,
    kernel: Vec<u8>,
    dtb: Vec<u8>,
    initramfs: Option<Vec<u8>>,
}

/// Verify and load kernel/DTB/optional initramfs directly from a single `.mzd` OS bundle file.
fn inspect_and_verify_mzd_file(mzd_path: &Path) -> Result<VerifiedUsbPayload, KexecError> {
    let cancel = AtomicBool::new(false);
    let mut reader = MzdBundleReader::open(mzd_path)?;
    let manifest = reader.manifest().clone();

    let kernel =
        reader.read_entry_bounded(manifest.kernel.as_str(), MAX_ZIMAGE_BYTES as u64, &cancel)?;
    let actual_k = Sha256::hash_bytes(&kernel);
    if actual_k != manifest.sha256.kernel {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB kernel SHA-256 mismatch: got {actual_k}, expected {}",
            manifest.sha256.kernel
        )));
    }

    let dtb =
        reader.read_entry_bounded(manifest.dtb.as_str(), MAX_LINUX_DTB_BYTES as u64, &cancel)?;
    let actual_d = Sha256::hash_bytes(&dtb);
    if actual_d != manifest.sha256.dtb {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB dtb SHA-256 mismatch: got {actual_d}, expected {}",
            manifest.sha256.dtb
        )));
    }

    let initramfs = match (&manifest.initramfs, &manifest.sha256.initramfs) {
        (Some(rel), Some(expected)) => {
            let buf =
                reader.read_entry_bounded(rel.as_str(), MAX_LINUX_INITRD_BYTES as u64, &cancel)?;
            let actual_i = Sha256::hash_bytes(&buf);
            if actual_i != *expected {
                return Err(KexecError::IntegrityMismatch(format!(
                    "Live-USB initramfs SHA-256 mismatch: got {actual_i}, expected {expected}"
                )));
            }
            Some(buf)
        }
        _ => None,
    };

    Ok(VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    })
}

/// Complete Fast USB Live-CD Dev Boot override workflow (fail-closed, zero flash writes).
pub fn run_live_usb_override(
    opts: &LiveUsbOptions,
    transport: &mut dyn KexecTransport,
) -> Result<LiveUsbOutcome, KexecError> {
    // 1. Loop guard: if already running a Live-USB kernel, exit cleanly with zero I/O.
    if let Ok(raw) = read_virtual_file_bounded(&opts.cmdline_path, 4096) {
        if let Ok(cmdline) = std::str::from_utf8(&raw) {
            if cmdline_has_token(cmdline, LIVE_USB_CMDLINE_GUARD) {
                return Ok(LiveUsbOutcome::AlreadyLiveUsb);
            }
        }
    }

    // 2. Verify and load Live-USB `.mzd` bundle into RAM.
    let bundle_path = opts.bundle.as_deref().ok_or_else(|| {
        KexecError::InvalidInput("live-usb-boot requires --bundle <FILE.mzd>".to_string())
    })?;
    let source = bundle_path.display().to_string();
    let VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    } = inspect_and_verify_mzd_file(bundle_path)?;

    // 3. Late FMVSS 111 Reverse check right before patching & kexec!
    if manifest.safety.defer_on_reverse
        && probe_reverse_engaged(opts.reverse_gpio_path.as_deref(), opts.reverse_active_low)?
    {
        return Ok(LiveUsbOutcome::DeferredOnReverse { source });
    }

    // 4. Patch /chosen/bootargs (+ optional linux,initrd-start/end) and splice zImage || DTB.
    let initrd_range = match &initramfs {
        Some(buf) => {
            let end = PHYS_LINUX_INITRD
                .checked_add(
                    u32::try_from(buf.len())
                        .map_err(|_| KexecError::InvalidInput("initramfs > u32".to_string()))?,
                )
                .ok_or_else(|| KexecError::InvalidInput("initramfs end overflow".to_string()))?;
            Some((PHYS_LINUX_INITRD, end))
        }
        None => None,
    };

    let mut append_args: Vec<&str> = Vec::new();
    if let Some(ref extra) = manifest.cmdline {
        append_args.push(extra.as_str());
    }
    append_args.push(LIVE_USB_CMDLINE_GUARD);

    let patched_dtb = patch_fdt_chosen(&dtb, &append_args, initrd_range)
        .map_err(|e| KexecError::InvalidInput(format!("patch Live-USB DTB /chosen: {e}")))?;
    let spliced = splice_zimage_with_dtb(&kernel, &patched_dtb)
        .map_err(|e| KexecError::InvalidInput(format!("splice Live-USB zImage+DTB: {e}")))?;

    let plan = plan_linux_kexec(spliced.bytes, patched_dtb, initramfs)?;
    if !opts.dry_run {
        execute_kexec_plan(&plan, transport, opts.load_only)?;
    }

    Ok(LiveUsbOutcome::LiveUsbReady {
        source,
        manifest: Box::new(manifest),
        plan: Box::new(plan),
    })
}
