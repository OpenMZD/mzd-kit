// SPDX-License-Identifier: GPL-3.0-or-later
//! Fast USB Live-CD Dev Boot override workflow, FMVSS 111 Reverse interlock, and escape hatches.

#![forbid(unsafe_code)]

use super::bundle::read_artifact_under_root;
use super::linux_ffi::linux_evdev_back_pressed;
use super::planner::{plan_linux_kexec, plan_stock_kexec_from_toob_file};
use super::usb_scan::scan_removable_usb_devices;
use super::{
    execute_kexec_plan, KexecError, KexecTransport, LiveUsbOptions, LiveUsbOutcome,
    LIVE_USB_CMDLINE_GUARD, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES, PHYS_LINUX_INITRD,
};
use crate::fdt::patch_fdt_chosen;
use crate::manifest::{parse_manifest, LiveUsbManifest, MAX_MANIFEST_BYTES};
use crate::sha256::Sha256;
use crate::toob::{read_regular_bounded, read_virtual_file_bounded};
use crate::zimage::{splice_zimage_with_dtb, MAX_ZIMAGE_BYTES};
use std::fs;
use std::path::{Path, PathBuf};

/// Check whether a `/proc/cmdline` string contains an exact whitespace-separated token.
pub fn cmdline_has_token(cmdline: &str, token: &str) -> bool {
    cmdline.split_whitespace().any(|t| t == token)
}

/// Strict removable USB block-device basename filter (`sda`, `sda1`, `sdb1`, ...).
/// Rejects every internal eMMC/SPI/MTD/loop/RAM/virtual device name.
pub fn is_removable_usb_block_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 3 || bytes[0] != b's' || bytes[1] != b'd' {
        return false;
    }
    if !bytes[2].is_ascii_lowercase() {
        return false;
    }
    if bytes.len() == 3 {
        return true;
    }
    bytes[3..].iter().all(|b| b.is_ascii_digit())
}

/// Return the parent whole-disk name for a removable USB device (`"sda1"` -> `"sda"`).
pub fn usb_parent_disk_name(name: &str) -> Option<&str> {
    if !is_removable_usb_block_name(name) {
        return None;
    }
    Some(&name[..3])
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

    // 1. Optional runtime state file published by guest userspace (active-HIGH, fail-closed on garbage).
    for candidate in [
        "/run/mzd-boot/reverse-active",
        "/run/greenlight/reverse-active",
    ] {
        let run_rev = Path::new(candidate);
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

/// Check whether a non-symlink regular file exists directly inside `dir`.
fn has_regular_marker(dir: &Path, filename: &str) -> bool {
    let path = dir.join(filename);
    match fs::symlink_metadata(&path) {
        Ok(m) => m.file_type().is_file(),
        Err(_) => false,
    }
}

/// Check host-level Stock escape flags (plus Linux `EVIOCGKEY` Back key when enabled).
pub fn is_escape_hatch_triggered(extra_flags: &[PathBuf], probe_evdev: bool) -> bool {
    let default_flags = [
        "/tmp/mzd-boot-escape-stock",
        "/run/mzd-boot-escape-stock",
        "/tmp/mzd-escape-hatch",
        "/run/mzd-escape-hatch",
        "/tmp/greenlight-escape-hatch",
        "/run/greenlight-escape-hatch",
    ];
    for p in default_flags {
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            return true;
        }
    }
    for p in extra_flags {
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            return true;
        }
    }
    probe_evdev && linux_evdev_back_pressed()
}

/// Unescape octal escapes (`\040`, `\011`, `\012`, `\134`) from `/proc/mounts` fields
/// (e.g. FAT32 volume labels with spaces such as `NO\040NAME` -> `NO NAME`).
pub fn unescape_proc_mounts_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Verify and load all artifacts referenced by `cmu-boot.toml` inside `usb_root`, returning
/// either a Stock escape trigger, `skip-once`, or verified `(manifest, zimage, dtb, initramfs)`.
pub(super) enum InspectedUsb {
    NotLiveUsb,
    BootStockMarker,
    SkipOnceMarker,
    Verified(Box<VerifiedUsbPayload>),
}

pub(super) struct VerifiedUsbPayload {
    pub(super) manifest: LiveUsbManifest,
    pub(super) kernel: Vec<u8>,
    pub(super) dtb: Vec<u8>,
    pub(super) initramfs: Option<Vec<u8>>,
}

pub(super) fn inspect_and_verify_usb_dir(usb_root: &Path) -> Result<InspectedUsb, KexecError> {
    // Escape marker ALWAYS takes priority over cmu-boot.toml!
    if has_regular_marker(usb_root, "boot-stock")
        || has_regular_marker(usb_root, "greenlight-boot-stock")
    {
        return Ok(InspectedUsb::BootStockMarker);
    }

    let manifest_path = usb_root.join("cmu-boot.toml");
    let manifest_meta = match fs::symlink_metadata(&manifest_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(InspectedUsb::NotLiveUsb),
        Err(e) => {
            return Err(KexecError::Io(format!(
                "lstat {}: {e}",
                manifest_path.display()
            )));
        }
    };
    if !manifest_meta.file_type().is_file() {
        return Err(KexecError::InvalidInput(format!(
            "{} is not a regular file",
            manifest_path.display()
        )));
    }

    if has_regular_marker(usb_root, "skip-once") {
        return Ok(InspectedUsb::SkipOnceMarker);
    }

    let manifest_bytes = read_regular_bounded(&manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|e| KexecError::Io(format!("read cmu-boot.toml: {e}")))?;
    let manifest_str = std::str::from_utf8(&manifest_bytes)
        .map_err(|e| KexecError::InvalidInput(format!("cmu-boot.toml is not valid UTF-8: {e}")))?;
    let manifest = parse_manifest(manifest_str)
        .map_err(|e| KexecError::InvalidInput(format!("invalid cmu-boot.toml: {e}")))?;

    let kernel = read_artifact_under_root(usb_root, &manifest.kernel, MAX_ZIMAGE_BYTES as u64)?;
    let actual_k = Sha256::hash_bytes(&kernel);
    if actual_k != manifest.kernel_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB kernel SHA-256 mismatch: got {actual_k}, expected {}",
            manifest.kernel_sha256
        )));
    }

    let dtb = read_artifact_under_root(usb_root, &manifest.dtb, MAX_LINUX_DTB_BYTES as u64)?;
    let actual_d = Sha256::hash_bytes(&dtb);
    if actual_d != manifest.dtb_sha256 {
        return Err(KexecError::IntegrityMismatch(format!(
            "Live-USB dtb SHA-256 mismatch: got {actual_d}, expected {}",
            manifest.dtb_sha256
        )));
    }

    let initramfs = match (&manifest.initramfs, &manifest.initramfs_sha256) {
        (Some(rel), Some(expected)) => {
            let buf = read_artifact_under_root(usb_root, rel, MAX_LINUX_INITRD_BYTES as u64)?;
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

    Ok(InspectedUsb::Verified(Box::new(VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    })))
}

/// Evaluate one scan pass across multiple USB candidate roots so that a `boot-stock` rescue
/// stick on ANY port ALWAYS preempts a Live-USB or verification error on another port.
#[cfg(any(target_os = "linux", test))]
pub(super) fn select_best_usb_in_pass<I>(
    items: I,
) -> (Option<(String, InspectedUsb)>, Option<KexecError>)
where
    I: IntoIterator<Item = (String, Result<InspectedUsb, KexecError>)>,
{
    let mut first_live: Option<(String, InspectedUsb)> = None;
    let mut first_err: Option<KexecError> = None;
    for (src, res) in items {
        match res {
            Ok(InspectedUsb::BootStockMarker) => {
                return (Some((src, InspectedUsb::BootStockMarker)), None);
            }
            Ok(InspectedUsb::NotLiveUsb) => {}
            Ok(other) => {
                if first_live.is_none() {
                    first_live = Some((src, other));
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    (first_live, first_err)
}

fn trigger_stock_escape(
    reason: String,
    opts: &LiveUsbOptions,
    transport: &mut dyn KexecTransport,
) -> Result<LiveUsbOutcome, KexecError> {
    if !opts.stock_toob_path.exists() {
        return Ok(LiveUsbOutcome::EscapeWithoutStock { reason });
    }
    let plan = plan_stock_kexec_from_toob_file(&opts.stock_toob_path)?;
    if !opts.dry_run {
        execute_kexec_plan(&plan, transport, opts.load_only)?;
    }
    Ok(LiveUsbOutcome::StockEscape {
        reason,
        plan: Box::new(plan),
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

    // 2. Early hold-back / host escape hatch check.
    if is_escape_hatch_triggered(&opts.extra_escape_flags, opts.probe_evdev) {
        return trigger_stock_escape(
            "hold-back escape hatch asserted".to_string(),
            opts,
            transport,
        );
    }

    // 3. Locate and verify Live-USB payload in RAM (unmounting any temporary probe mount
    //    BEFORE Reverse check or SYS_kexec_load!).
    let inspected: Option<(String, InspectedUsb)> = if let Some(ref dir) = opts.usb_dir {
        let res = inspect_and_verify_usb_dir(dir)?;
        Some((dir.display().to_string(), res))
    } else if opts.scan_dev {
        scan_removable_usb_devices(opts.poll_ms)?
    } else {
        return Err(KexecError::InvalidInput(
            "must specify either --usb-dir <DIR> or --scan-dev".to_string(),
        ));
    };

    let (source, payload) = match inspected {
        Some((src, InspectedUsb::BootStockMarker)) => {
            return trigger_stock_escape(
                format!("USB boot-stock escape marker on {src}"),
                opts,
                transport,
            );
        }
        Some((src, InspectedUsb::SkipOnceMarker)) => {
            return Ok(LiveUsbOutcome::SkippedOnce { source: src });
        }
        Some((_, InspectedUsb::NotLiveUsb)) | None => {
            return Ok(LiveUsbOutcome::NoUsbFound);
        }
        Some((src, InspectedUsb::Verified(v))) => (src, *v),
    };

    let VerifiedUsbPayload {
        manifest,
        kernel,
        dtb,
        initramfs,
    } = payload;

    // 4. Late FMVSS 111 Reverse check right before patching & kexec!
    if manifest.safety.defer_on_reverse
        && probe_reverse_engaged(opts.reverse_gpio_path.as_deref(), opts.reverse_active_low)?
    {
        return Ok(LiveUsbOutcome::DeferredOnReverse { source });
    }

    // 5. Patch /chosen/bootargs (+ optional linux,initrd-start/end) and splice zImage || DTB.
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
