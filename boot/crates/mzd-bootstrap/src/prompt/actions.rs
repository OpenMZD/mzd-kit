// SPDX-License-Identifier: GPL-3.0-or-later
//! Prompt choice execution: Live-USB Try, Direct Stage 2 `kexec-stock`, canonical `MZF1`
//! factory Sector-0 recovery, and scratch uninstall resume (zero Stock rootfs writes).

use super::{
    BundleInfo, OemPromptArgs, PromptState, SessionLifecycle, TwoStagePayloads, report_error,
};
use crate::exit_err;
use crate::sys::{
    UsbLog, check_battery_voltage, copy_file_mode_0700, do_cmu_reboot, is_regular_non_symlink,
    is_reverse_engaged, remount_usb_rw_if_ro, sha256_file, sync_fs,
};
use anyhow::{Context, Result, bail};
use mzd_boot_kexec::toob::{
    TOOB_SECTOR_SIZE, extract_stock_from_toob_bytes, read_regular_bounded, read_ro_prefix_exact,
};
use mzd_boot_layout::recovery::{RECOVERY_DIR_NAME, RECOVERY_SECTOR0_FILE, RecoveryOperation};
use option_a2_ffx00::mzf1::read_mzf1_anchor;
use option_a2_ffx00::validate_factory_sector0;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const STOCK_SNAPSHOT_BYTES: usize = 7_784 * TOOB_SECTOR_SIZE;
const MAX_OPTION_A2_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_FFX_CONFIRM_BYTES: u64 = 22_908_928;

pub(super) fn execute_choice(
    args: &OemPromptArgs,
    live_cmu: bool,
    work_dir: &Path,
    bundle: &BundleInfo,
    choice: &str,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> Result<()> {
    match choice {
        "cancel" | "rejected" => {
            log.log(format!(
                "OEM_PROMPT_DONE: action={choice} status=ok writes=0"
            ));
            Ok(())
        }
        "try" => execute_try(args, live_cmu, work_dir, bundle, state, log),
        "install" | "resume" => {
            execute_install_or_resume(args, live_cmu, work_dir, bundle, choice, state, log)
        }
        other => bail!("OEM_PROMPT_ABORT: unexpected_choice={other}"),
    }
}

fn execute_try(
    args: &OemPromptArgs,
    live_cmu: bool,
    work_dir: &Path,
    bundle: &BundleInfo,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> Result<()> {
    if is_reverse_engaged(None, &args.root, live_cmu) {
        report_error(
            state,
            live_cmu,
            13,
            "Cannot start",
            "Shift out of Reverse and try again.",
        );
        return Err(exit_err(13, "OEM_TRY_REFUSED: reverse_engaged"));
    }
    log.flush();
    let _usb_ro = remount_usb_rw_if_ro(&args.usb_dir, live_cmu, args.no_remount)?;
    reset_stale_bootloop_state(&args.usb_dir, work_dir);
    let status = Command::new(work_dir.join("mzd-carrier"))
        .args([
            "boot",
            "--no-bootloop-track",
            "--extra-cmdline",
            "mzd_boot.live_usb=1",
            "--boot-dir",
        ])
        .arg(&args.usb_dir)
        .arg("--quiesce-mount")
        .arg(&args.usb_dir)
        .status()
        .context("exec mzd-carrier boot")?;
    if status.success() {
        return Ok(());
    }
    let rc = status.code().unwrap_or(15);
    report_error(
        state,
        live_cmu,
        rc,
        &format!("Could not start {}", bundle.os_label),
        carrier_error_msg(rc),
    );
    Err(exit_err(rc as u8, format!("OEM_TRY_FAILED rc={rc}")))
}

fn execute_install_or_resume(
    args: &OemPromptArgs,
    live_cmu: bool,
    work_dir: &Path,
    bundle: &BundleInfo,
    choice: &str,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> Result<()> {
    if is_reverse_engaged(None, &args.root, live_cmu) {
        report_error(
            state,
            live_cmu,
            13,
            "Cannot continue",
            "Shift out of Reverse and into Park before continuing.",
        );
        return Err(exit_err(13, "OEM_INSTALL_REFUSED: reverse_engaged"));
    }
    if check_battery_voltage(None, &args.root).is_err() {
        report_error(
            state,
            live_cmu,
            1,
            "Battery voltage too low",
            "Start the engine and try again.",
        );
        bail!("OEM_INSTALL_REFUSED: low_battery_voltage");
    }
    let s2_mode = if choice == "resume" && bundle.resume_op == Some(RecoveryOperation::Uninstall) {
        "path-a-uninstall"
    } else {
        "confirm-install"
    };
    if let Some(ts) = &bundle.two_stage {
        if let Err(err) =
            stage_direct_stage2_and_kexec(args, live_cmu, work_dir, bundle, ts, s2_mode, log)
        {
            report_error(
                state,
                live_cmu,
                1,
                "Could not start installer",
                &err.to_string(),
            );
            return Err(err);
        }
        return Ok(());
    }
    if choice == "resume"
        && bundle.resume_op == Some(RecoveryOperation::Uninstall)
        && let Some(a2_src) = &bundle.option_a2_src
    {
        return run_scratch_uninstall_resume(args, live_cmu, work_dir, bundle, a2_src, state, log);
    }

    report_error(
        state,
        live_cmu,
        1,
        "Installer unavailable",
        "This USB drive does not contain Two-Stage installer payloads.",
    );
    bail!("OEM_INSTALL_ABORT: two_stage_payloads_required")
}

fn stage_direct_stage2_and_kexec(
    args: &OemPromptArgs,
    live_cmu: bool,
    work_dir: &Path,
    bundle: &BundleInfo,
    ts: &TwoStagePayloads,
    s2_mode: &str,
    log: &mut UsbLog,
) -> Result<()> {
    let mut stock_img = read_ro_prefix_exact(Path::new("/dev/ffx00"), STOCK_SNAPSHOT_BYTES)
        .map_err(|e| anyhow::anyhow!("read /dev/ffx00 snapshot: {e}"))?;

    if extract_stock_from_toob_bytes(&stock_img).is_err() {
        let s0 = recover_factory_sector0(&args.usb_dir, Path::new("/dev/mmcblk0boot1"))
            .context("missing_factory_sector0_for_non_stock_ffx00")?;
        stock_img[..TOOB_SECTOR_SIZE].copy_from_slice(&s0);
        extract_stock_from_toob_bytes(&stock_img)
            .map_err(|e| anyhow::anyhow!("invalid spliced TOOB snapshot: {e}"))?;
        log.log("OEM_FACTORY_BACKUP: spliced_verified_sector0");
    }

    let (stock_ram, ko_ram, ov_ram) = (
        work_dir.join("stage2-stock-ffx00.ram.bin"),
        work_dir.join("stage2-oc_kexec_jump.ko"),
        work_dir.join("stage2-overlay.bin"),
    );
    fs::write(&stock_ram, &stock_img)?;
    fs::copy(args.usb_dir.join(&ts.kexec_module_rel), &ko_ram)?;
    fs::copy(args.usb_dir.join(&ts.stage2_overlay_rel), &ov_ram)?;
    if sha256_file(&ko_ram)?.to_hex() != ts.kexec_module_sha256 {
        bail!("kexec_module_sha256_mismatch");
    }

    let mut cmd = Command::new(work_dir.join("mzd-carrier"));
    cmd.args(["kexec-stock", "--ffx00-image"])
        .arg(&stock_ram)
        .arg("--via-kexec-module")
        .arg(&ko_ram)
        .arg("--stage2-overlay")
        .arg(&ov_ram)
        .args([
            "--expected-stage2-overlay-sha256",
            &ts.stage2_overlay_sha256,
        ])
        .arg("--quiesce-mount")
        .arg(&args.usb_dir);
    if s2_mode == "path-a-uninstall" {
        cmd.args(["--stage2-action", "path-a-uninstall"]);
        if bundle.clean_name != "<unnamed>" {
            cmd.args(["--os-name", &bundle.clean_name]);
        }
    } else {
        cmd.args(["--initial-screen", s2_mode]);
    }
    log.log(format!("OEM_STAGE2_DIRECT_EXEC: mode={s2_mode}"));
    log.flush();
    if live_cmu {
        sync_fs();
    }
    let st = cmd.status().context("exec mzd-carrier kexec-stock")?;
    if !st.success() {
        bail!("mzd-carrier kexec-stock exited with {st}");
    }
    Ok(())
}

/// Recover a canonically validated 512 B factory Stock Sector 0 from USB recovery backup
/// or the mirrored A/B `MZF1` anchor on `boot1` via `mzd-option-a2-ffx00`.
pub(crate) fn recover_factory_sector0(
    usb_dir: &Path,
    boot1_dev: &Path,
) -> Option<[u8; TOOB_SECTOR_SIZE]> {
    for cand in [
        usb_dir.join(RECOVERY_DIR_NAME).join(RECOVERY_SECTOR0_FILE),
        usb_dir.join("factory-sector0.bin"),
    ] {
        if is_regular_non_symlink(&cand)
            && let Ok(bytes) = read_regular_bounded(&cand, TOOB_SECTOR_SIZE as u64)
            && let Ok(arr) = <[u8; TOOB_SECTOR_SIZE]>::try_from(bytes.as_slice())
            && validate_factory_sector0(&arr).is_ok()
        {
            return Some(arr);
        }
    }
    read_mzf1_anchor(boot1_dev)
        .ok()
        .flatten()
        .map(|load| load.anchor.factory_sector0)
}

fn run_scratch_uninstall_resume(
    args: &OemPromptArgs,
    live_cmu: bool,
    work_dir: &Path,
    bundle: &BundleInfo,
    a2_src: &Path,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> Result<()> {
    let len = fs::symlink_metadata(a2_src)?.len();
    if len == 0 || len > MAX_OPTION_A2_BYTES {
        bail!("invalid_option_a2_size={len}");
    }
    let staged = work_dir.join("option-a2-ffx00");
    copy_file_mode_0700(a2_src, &staged)?;
    let _usb_ro = remount_usb_rw_if_ro(&args.usb_dir, live_cmu, args.no_remount)?;

    let confirm_bytes = fs::read_to_string("/sys/block/ffx00/size")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| (16_384..=262_144).contains(&secs))
        .map_or(DEFAULT_FFX_CONFIRM_BYTES, |secs| secs * 512);

    let mut cmd = Command::new(&staged);
    cmd.args([
        "path-a-uninstall",
        "--target",
        "/dev/ffx00",
        "--mbr-dev",
        "/dev/mmcblk0",
        "--p1-dev",
        "/dev/mmcblk0p1",
        "--p1-dir",
        "/tmp/mnt/resources",
        "--p3-dir",
        "/tmp/mzd-p3",
        "--os-name",
        &bundle.os_label,
        "--min-scratch-bytes",
        "3221225472",
    ])
    .arg("--scratch-dir")
    .arg(&args.usb_dir)
    .arg("--progress-file")
    .arg(work_dir.join("progress.json"));
    if Path::new("/dev/mmcblk0boot1").exists() {
        cmd.args(["--boot1", "/dev/mmcblk0boot1"]);
    }
    if live_cmu {
        cmd.args([
            "--i-have-human-signoff-and-backup",
            "--confirm-device-size",
            &confirm_bytes.to_string(),
        ]);
    } else {
        cmd.arg("--allow-regular-file");
    }
    let st = cmd.status().context("exec option-a2-ffx00")?;
    if !st.success() {
        report_error(
            state,
            live_cmu,
            st.code().unwrap_or(1),
            "Action did not finish",
            "No changes were applied. Check the USB log and try again.",
        );
        bail!("option-a2-ffx00 exited with {st}");
    }
    reboot_with_overlay(state, live_cmu, args.no_reboot, log);
    Ok(())
}

fn reset_stale_bootloop_state(usb_dir: &Path, work_dir: &Path) {
    let st_path = usb_dir.join("cmu-boot.state");
    if !is_regular_non_symlink(&st_path) {
        return;
    }
    let text = fs::read_to_string(&st_path).unwrap_or_default();
    if text.lines().any(|l| l == "status=settled")
        && !text
            .lines()
            .any(|l| l == "remaining_attempts=0" || l == "skip_next_boot=true")
    {
        return;
    }
    let settled = Command::new(work_dir.join("mzd-carrier"))
        .args(["settle", "--boot-dir"])
        .arg(usb_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !settled {
        let _ = fs::remove_file(&st_path);
    }
}

fn reboot_with_overlay(
    state: &Arc<Mutex<PromptState>>,
    live_cmu: bool,
    no_reboot: bool,
    log: &mut UsbLog,
) {
    if let Ok(mut st) = state.lock() {
        st.lifecycle = SessionLifecycle::Rebooting;
    }
    log.flush();
    do_cmu_reboot(live_cmu, no_reboot);
    if live_cmu && !no_reboot {
        thread::sleep(Duration::from_secs(15));
    }
}

fn carrier_error_msg(rc: i32) -> &'static str {
    match rc {
        10 => "USB manifest is missing or invalid.",
        11 => "USB files failed integrity verification.",
        12 => "Boot attempts limit reached on USB stick.",
        13 => "Shift out of Reverse and try again.",
        14 => "Boot was canceled.",
        15 => "USB drive could not be prepared.",
        _ => "No changes were applied. Check the USB log and try again.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_kexec::toob::TOOB_MAGIC;
    use option_a2_ffx00::mzf1::{MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor};
    use option_a2_ffx00::preflight::MIN_BOOT1_BYTES;
    use option_a2_ffx00::sha256::Digest;

    fn sample_factory_sector0() -> [u8; TOOB_SECTOR_SIZE] {
        let mut s0 = [0u8; TOOB_SECTOR_SIZE];
        s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        s0[4..8].copy_from_slice(&1u32.to_le_bytes());
        s0[64..68].copy_from_slice(&0u32.to_le_bytes());
        s0[68..72].copy_from_slice(&20u32.to_le_bytes());
        s0[72..76].copy_from_slice(&4096u32.to_le_bytes());
        s0[76..80].copy_from_slice(&1u32.to_le_bytes());
        s0[80..84].copy_from_slice(&8u32.to_le_bytes());
        s0
    }

    #[test]
    fn canonical_mzf1_recovery_enforces_crc_version_and_slot_fallback() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-mzf1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        let s0 = sample_factory_sector0();
        let anchor = Mzf1Anchor::new(s0, Digest([0xaa; 32]), 0x00)
            .map_err(|e| anyhow::anyhow!("build Mzf1Anchor: {e}"))?;
        let encoded = anchor.encode();

        let boot1_path = dir.join("boot1.img");
        let (off_a, off_b) = (MZF1_SLOT_A_OFFSET as usize, MZF1_SLOT_B_OFFSET as usize);
        let mut boot1 = vec![0u8; MIN_BOOT1_BYTES as usize];
        boot1[off_a..off_a + encoded.len()].copy_from_slice(&encoded);
        boot1[off_b..off_b + encoded.len()].copy_from_slice(&encoded);
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(recover_factory_sector0(&dir, &boot1_path), Some(s0));

        // Torn Slot A (bad version=0) must fall back cleanly to valid Slot B.
        boot1[off_a + 4..off_a + 8].copy_from_slice(&0u32.to_le_bytes());
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(recover_factory_sector0(&dir, &boot1_path), Some(s0));

        // Corrupt Slot B's CRC-32 as well -> must fail closed (None).
        let crc_pos = off_b + encoded.len() - 1;
        boot1[crc_pos] ^= 0xff;
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(recover_factory_sector0(&dir, &boot1_path), None);

        // Invalid USB factory-sector0.bin rejected; valid accepted.
        let mut bad_s0 = s0;
        bad_s0[76..80].copy_from_slice(&8192u32.to_le_bytes());
        fs::write(dir.join("factory-sector0.bin"), bad_s0)?;
        assert_eq!(recover_factory_sector0(&dir, &boot1_path), None);

        fs::write(dir.join("factory-sector0.bin"), s0)?;
        assert_eq!(recover_factory_sector0(&dir, &boot1_path), Some(s0));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
