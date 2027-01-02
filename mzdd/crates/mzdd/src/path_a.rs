// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage (`MZB1` on `boot1` + `mmcblk0p4:/mzd-boot/next-action`) lifecycle handoff helpers:
//! boot menu, reboot-to-stock, factory restore, USB Try/Install, and bounded-stderr helper reaping.

mod diag;
mod next_action;
mod persist_mount;
mod reboot;
#[cfg(test)]
mod staged_fs_tests;
mod staged_update;
mod staged_worker;
#[cfg(test)]
mod staged_worker_tests;
#[cfg(test)]
mod tests;
mod wifi_ap;

pub(crate) use diag::*;
#[cfg(test)]
pub(crate) use next_action::*;
pub(crate) use persist_mount::*;
pub(crate) use reboot::*;
pub(crate) use staged_update::*;
pub(crate) use staged_worker::*;
pub(crate) use wifi_ap::*;

use mzd_protocol::UsbUpdateMode;
use mzdd_core::engine::UsbUpdateRequest;
use mzdd_core::power::verify_stock_backup;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

pub(crate) const BOOT_MENU_RAN_MARKER: &str = "/run/mzd-boot/menu-ran";
pub(super) const MZD_BOOT_BIN: &str = "/bin/mzd-boot";
const MAX_HELPER_STDERR_BYTES: usize = 4096;

/// Run a lifecycle helper binary (`mzd-boot` / `mzd-carrier`), drain stderr with a bounded 4 KiB
/// capture (never blocking the child on pipe backpressure and never discarding errors silently),
/// explicitly reap the child (`child.wait()`), and log loudly on spawn failure or non-zero exit.
pub(crate) fn spawn_and_wait_logged(bin: &str, args: &[String]) -> Result<(), String> {
    if !Path::new(bin).is_file() {
        let msg = format!("lifecycle helper not found: {bin}");
        eprintln!("mzdd: {msg}");
        return Err(msg);
    }
    let mut child = match Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("failed to spawn {bin} {args:?}: {e}");
            eprintln!("mzdd: {msg}");
            return Err(msg);
        }
    };

    let mut stderr_buf = Vec::new();
    let mut stderr_truncated = false;
    if let Some(mut err_pipe) = child.stderr.take() {
        let mut chunk = [0u8; 512];
        loop {
            match err_pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if stderr_buf.len() < MAX_HELPER_STDERR_BYTES {
                        let keep = n.min(MAX_HELPER_STDERR_BYTES - stderr_buf.len());
                        stderr_buf.extend_from_slice(&chunk[..keep]);
                        if keep < n {
                            stderr_truncated = true;
                        }
                    } else {
                        stderr_truncated = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let raw = String::from_utf8_lossy(&stderr_buf);
            let trimmed = raw.trim();
            let detail = if trimmed.is_empty() {
                "(no stderr)".to_owned()
            } else if stderr_truncated {
                format!("{trimmed} [truncated]")
            } else {
                trimmed.to_owned()
            };
            let msg = format!("helper {bin} {args:?} failed (exit={status}): {detail}");
            eprintln!("mzdd: {msg}");
            Err(msg)
        }
        Err(e) => {
            let msg = format!("wait failed for {bin} {args:?}: {e}");
            eprintln!("mzdd: {msg}");
            Err(msg)
        }
    }
}

pub(crate) fn cmdline_requests_skip_menu(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.skip_menu=1")
}

pub(crate) fn cmdline_has_live_usb(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.live_usb=1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootMenuPlan {
    PathANextAction,
    LiveUsbHardwareRestart,
    Unavailable,
}

pub(crate) fn choose_boot_menu_plan(path_a_available: bool, live_usb: bool) -> BootMenuPlan {
    if path_a_available {
        BootMenuPlan::PathANextAction
    } else if live_usb {
        BootMenuPlan::LiveUsbHardwareRestart
    } else {
        BootMenuPlan::Unavailable
    }
}

pub(crate) fn build_usb_try_args(bundle_path: &str, stock_backup: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "live-usb-boot".to_owned(),
        "--bundle".to_owned(),
        bundle_path.to_owned(),
    ];
    if let Some(backup) = stock_backup {
        args.push("--stock-toob".to_owned());
        args.push(backup.to_string_lossy().into_owned());
    }
    args.push("--cmdline-file".to_owned());
    args.push("/dev/null".to_owned());
    args.push("--no-evdev".to_owned());
    args
}

pub(crate) fn invoke_boot_menu<F: FnMut()>(
    live_usb: bool,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    mut before_reboot: F,
) {
    let p4_available = path_a_p4_has_os_meta();
    match choose_boot_menu_plan(p4_available, live_usb) {
        BootMenuPlan::PathANextAction => {
            if let Err(e) = request_path_a_next_action("menu", flight, now_ms, &mut before_reboot) {
                eprintln!("mzdd: Path A boot menu handoff failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot_handoff menu failed ({e})"),
                );
            }
        }
        BootMenuPlan::LiveUsbHardwareRestart => {
            eprintln!(
                "mzdd: boot menu via Live-USB Try hardware restart (Bone-Stock /dev/ffx00; interactive Linux 7 menu retired)"
            );
            flight.record(now_ms, "lifecycle", "boot_menu: live_usb hardware restart");
            if let Err(e) = prepare_and_hardware_reboot(
                "live-usb-boot-menu-exit",
                flight,
                now_ms,
                &mut before_reboot,
            ) {
                eprintln!("mzdd: Live-USB boot-menu hardware restart failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("boot_menu: live_usb restart failed ({e})"),
                );
            }
        }
        BootMenuPlan::Unavailable => {
            eprintln!(
                "mzdd: boot menu unavailable (no Two-Stage /dev/mmcblk0p4 and live_usb=false; interactive Linux 7 menu retired)"
            );
            flight.record(now_ms, "lifecycle", "boot_menu: unavailable");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebootStockPlan {
    PathANextAction,
    LiveUsbHardwareRestart,
    Unavailable,
}

pub(crate) fn choose_reboot_stock_plan(path_a_available: bool, live_usb: bool) -> RebootStockPlan {
    if path_a_available {
        RebootStockPlan::PathANextAction
    } else if live_usb {
        RebootStockPlan::LiveUsbHardwareRestart
    } else {
        RebootStockPlan::Unavailable
    }
}

pub(crate) fn invoke_reboot_stock<F: FnMut()>(
    live_usb: bool,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    mut before_reboot: F,
) {
    let p4_available = path_a_p4_has_os_meta();
    match choose_reboot_stock_plan(p4_available, live_usb) {
        RebootStockPlan::PathANextAction => {
            eprintln!("mzdd: reboot-stock via Two-Stage MZB1 next-action=boot-stock (live_usb={live_usb})");
            flight.record(
                now_ms,
                "lifecycle",
                "reboot-stock: path_a next-action=boot-stock",
            );
            if let Err(e) =
                request_path_a_next_action("boot-stock", flight, now_ms, &mut before_reboot)
            {
                eprintln!("mzdd: Two-Stage next-action=boot-stock failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot-stock: path_a failed ({e})"),
                );
                if live_usb {
                    eprintln!(
                        "mzdd: Two-Stage next-action failed in Live-USB Try mode; sleeping LVDS and issuing hardware restart"
                    );
                    flight.record(
                        now_ms,
                        "lifecycle",
                        "reboot-stock: fallback live_usb hardware restart",
                    );
                    if let Err(re) = prepare_and_hardware_reboot(
                        "live-usb-reboot-stock-fallback",
                        flight,
                        now_ms,
                        &mut before_reboot,
                    ) {
                        eprintln!("mzdd: hardware restart failed: {re}");
                        flight.record(
                            now_ms,
                            "lifecycle",
                            &format!("reboot-stock: hardware restart failed ({re})"),
                        );
                    }
                }
            }
        }
        RebootStockPlan::LiveUsbHardwareRestart => {
            eprintln!(
                "mzdd: reboot-stock via Live-USB Try hardware restart (Bone-Stock /dev/ffx00)"
            );
            flight.record(
                now_ms,
                "lifecycle",
                "reboot-stock: live_usb hardware restart",
            );
            if let Err(e) = prepare_and_hardware_reboot(
                "live-usb-reboot-stock",
                flight,
                now_ms,
                &mut before_reboot,
            ) {
                eprintln!("mzdd: Live-USB reboot-stock hardware restart failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot-stock: live_usb restart failed ({e})"),
                );
            }
        }
        RebootStockPlan::Unavailable => {
            eprintln!(
                "mzdd: reboot-stock unavailable (no Two-Stage /dev/mmcblk0p4 and live_usb=false)"
            );
            flight.record(now_ms, "lifecycle", "reboot-stock: unavailable");
        }
    }
}

pub(crate) fn invoke_uninstall<F: FnMut()>(
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) {
    if path_a_p4_has_os_meta() {
        if let Err(e) = request_path_a_next_action("confirm-restore", flight, now_ms, before_reboot)
        {
            eprintln!(
                "mzdd: Two-Stage restore-factory handoff failed (refusing inline fallback): {e}"
            );
            flight.record(
                now_ms,
                "lifecycle",
                &format!("reboot_handoff confirm-restore failed ({e})"),
            );
        }
        return;
    }
    eprintln!(
        "mzdd: refusing restore-factory — Two-Stage /dev/mmcblk0p4 not installed (legacy Split-TOOB retired)"
    );
}

pub(crate) fn invoke_usb_update<F: FnMut()>(
    req: &UsbUpdateRequest,
    stock_backup: &Path,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) {
    if req.mode == UsbUpdateMode::ApplyStaged {
        // Handled exclusively by the cancellable async staged-update flow in `lifecycle.rs`.
        return;
    }
    if req.bundle.bundle_dir.is_empty() {
        eprintln!(
            "mzdd: WARNING: refusing USB update ({:?}) with empty bundle_dir",
            req.mode
        );
        flight.record(
            now_ms,
            "lifecycle",
            &format!("usb_update {:?} refused (empty bundle_dir)", req.mode),
        );
        return;
    }
    match req.mode {
        UsbUpdateMode::Try => {
            let backup_opt = verify_stock_backup(stock_backup).then_some(stock_backup);
            let args = build_usb_try_args(&req.bundle.bundle_dir, backup_opt);
            if let Err(e) = spawn_and_wait_logged(MZD_BOOT_BIN, &args) {
                eprintln!("mzdd: WARNING: USB Try mzd-boot invocation failed: {e}");
                flight.record(now_ms, "lifecycle", &format!("usb_try failed ({e})"));
            }
        }
        UsbUpdateMode::Install => {
            if path_a_p4_has_os_meta() {
                if let Err(e) =
                    request_path_a_next_action("confirm-install", flight, now_ms, before_reboot)
                {
                    eprintln!(
                        "mzdd: Two-Stage confirm-install handoff failed (refusing inline fallback): {e}"
                    );
                    flight.record(
                        now_ms,
                        "lifecycle",
                        &format!("reboot_handoff confirm-install failed ({e})"),
                    );
                }
                return;
            }
            eprintln!(
                "mzdd: refusing USB Install: Two-Stage /dev/mmcblk0p4 not installed (install from Stock Mazda Connect)"
            );
        }
        UsbUpdateMode::ApplyStaged => unreachable!("handled above"),
    }
}
