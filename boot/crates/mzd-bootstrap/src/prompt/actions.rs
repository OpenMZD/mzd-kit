// SPDX-License-Identifier: GPL-3.0-or-later
//! Prompt choice execution: in-process `mzd_carrier` Live-USB Try Once and Direct Boot Menu /
//! Recovery `kexec-stock`, dynamic `/dev/ffx00` Stock TOOB snapshotting (supporting 74.00.324A
//! `7,784` sectors, 4A ADR 74.00.333A `7,786` sectors, etc.), and canonical `MZF1` factory
//! Sector-0 recovery (zero Stock rootfs writes, zero external carrier binary).

use super::{BundleInfo, OemPromptArgs, PromptState, RecoveryPayloads, report_error};
use crate::sys::{
    UsbLog, check_battery_voltage, is_regular_non_symlink, is_reverse_engaged, sync_fs,
    verify_live_bootloader_allowlist, verify_stock_kernel_compatible,
};
use crate::{ExitError, exit_err};
use anyhow::{Context, Result, bail};
use mzd_boot_kexec::kexec::MzdBundleReader;
use mzd_boot_kexec::sha256::Sha256;
use mzd_boot_kexec::toob::{
    ExtractedToobStock, TOOB_SECTOR_SIZE, extract_stock_from_toob_bytes, read_regular_bounded,
    read_ro_prefix_exact,
};
use mzd_boot_layout::recovery::{RECOVERY_DIR_NAME, RECOVERY_SECTOR0_FILE, RecoveryOperation};
use mzd_carrier::flash_helper::{
    MAX_STAGE2_OVERLAY_BYTES, Stage2OverlayAction, Stage2OverlayBuildInputs,
    build_stage2_overlay_initrd, patch_cmdline_for_stage2_menu,
};
use mzd_carrier::kexec_stock::{
    DEFAULT_EMMC_USER_DEV, DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE,
    DEFAULT_STOCK_MEM_SIZE_BYTES, StockKexecInputs, execute_stock_pid1_via_module,
    plan_stock_kexec, switch_emmc_to_user_area,
};
use mzd_carrier::platform::{PlatformConfig, native_platform};
use mzd_carrier::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, module_supports_glk2_cached, module_supports_stock_pid1,
};
use mzd_carrier::vip_keepalive::VipHeartbeatGuard;
use mzd_carrier::{BootOutcome, FallthroughReason, execute_boot};
use option_a2_ffx00::mzf1::read_mzf1_anchor;
use option_a2_ffx00::{probe_ffx00_size_bytes, validate_factory_sector0_for_total};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const STOCK_KERNEL_UPDATE_TITLE: &str = "Mazda Connect update required";
const STOCK_KERNEL_UPDATE_MSG: &str =
    "Update Mazda Connect to 74.00.324A first — no changes were made.";
const BOOTLOADER_REFUSED_TITLE: &str = "Unsupported Mazda bootloader";
const BOOTLOADER_REFUSED_MSG: &str =
    "This car's factory bootloader is not recognized — no changes were made.";

/// Fail-closed pre-`SYS_init_module(oc_kexec_jump.ko)` hardware gates shared across ALL
/// `mzd-bootstrap` kexec paths (Try Once, Install, Boot Menu, Resume):
/// 1. Stock `3.0.35` `/proc/kallsyms` ABI match for all 9 `oc_kexec_jump.c` symbol addresses
///    (`70.00.367A` / `74.x` NA/EU/4A only; refuses older `v55`/`v59`/early `v70` with 0 writes).
/// 2. Single canonical read-only SPI-NOR `mtd0..mtd3` allowlist + `mtd1[0] == 0xff` preflight.
fn verify_pre_kexec_hardware_gates(
    args: &OemPromptArgs,
    live_cmu: bool,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> Result<()> {
    if let Err(err) = verify_stock_kernel_compatible(&args.root) {
        log.log(format!(
            "OEM_PREFLIGHT_REFUSED: stock_kernel_incompatible detail={err}"
        ));
        log.flush();
        report_error(
            state,
            live_cmu,
            1,
            STOCK_KERNEL_UPDATE_TITLE,
            STOCK_KERNEL_UPDATE_MSG,
        );
        return Err(err);
    }
    match verify_live_bootloader_allowlist(&args.root) {
        Ok(rep) => {
            log.log(format!(
                "OEM_MTD_PREFLIGHT_PASS: mtd0={} mtd1=0x{:02x} mtd2={} mtd3={}",
                rep.mtd0.sha256, rep.mtd1_first_byte, rep.mtd2.sha256, rep.mtd3.sha256
            ));
            Ok(())
        }
        Err(err) => {
            log.log(format!(
                "OEM_PREFLIGHT_REFUSED: bootloader_allowlist detail={err}"
            ));
            log.flush();
            report_error(
                state,
                live_cmu,
                1,
                BOOTLOADER_REFUSED_TITLE,
                BOOTLOADER_REFUSED_MSG,
            );
            Err(err)
        }
    }
}

pub(super) fn execute_choice(
    args: &OemPromptArgs,
    live_cmu: bool,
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
        "try" => execute_try(args, live_cmu, bundle, state, log),
        "install" | "resume" | "menu" => {
            execute_install_or_menu(args, live_cmu, bundle, choice, state, log)
        }
        other => bail!("OEM_PROMPT_ABORT: unexpected_choice={other}"),
    }
}

fn execute_try(
    args: &OemPromptArgs,
    live_cmu: bool,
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
    verify_pre_kexec_hardware_gates(args, live_cmu, state, log)?;
    let mzd_path = bundle
        .bundle_path
        .as_deref()
        .context("OEM_TRY_ABORT: missing_mzd_bundle_path")?;

    log.log(format!(
        "OEM_TRY_EXEC: in_process_carrier bundle={}",
        mzd_path.display()
    ));
    log.flush();

    let cfg = PlatformConfig {
        boot_mount_path: Some(args.usb_dir.clone()),
        quiesce_mount_path: args.usb_dir.clone(),
        extra_cmdline: Some("mzd_boot.live_usb=1".to_string()),
        ..PlatformConfig::default()
    };
    let mut plat = native_platform(cfg);

    match execute_boot(mzd_path, "", plat.as_mut()) {
        BootOutcome::Chainloaded { .. } => Ok(()),
        BootOutcome::FallthroughToStock { reason } => {
            let rc = reason.exit_code();
            report_error(
                state,
                live_cmu,
                rc,
                &format!("Could not start {}", bundle.os_label),
                fallthrough_user_msg(&reason),
            );
            Err(exit_err(
                rc as u8,
                format!("OEM_TRY_FAILED [{}]: {reason}", reason.code_label()),
            ))
        }
    }
}

fn execute_install_or_menu(
    args: &OemPromptArgs,
    live_cmu: bool,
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
    verify_pre_kexec_hardware_gates(args, live_cmu, state, log)?;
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

    let Some(rec) = &bundle.recovery else {
        report_error(
            state,
            live_cmu,
            1,
            "Installer unavailable",
            "This OS bundle does not include Boot Menu / Recovery files.",
        );
        bail!("OEM_INSTALL_ABORT: recovery_payloads_required");
    };

    let action = if choice == "resume" && bundle.resume_op == Some(RecoveryOperation::Uninstall) {
        Stage2OverlayAction::PathAUninstall {
            os_name: (bundle.clean_name != "<unnamed>").then(|| bundle.clean_name.clone()),
            scratch_dev: None,
        }
    } else if choice == "menu" {
        Stage2OverlayAction::Menu {
            initial_screen: "menu".to_string(),
            bench_stdin: false,
        }
    } else {
        Stage2OverlayAction::Menu {
            initial_screen: "confirm-install".to_string(),
            bench_stdin: false,
        }
    };

    if let Err(err) = launch_recovery_in_process(args, live_cmu, rec, action, choice, log) {
        if err
            .downcast_ref::<ExitError>()
            .is_some_and(|e| e.code == 13)
        {
            report_error(
                state,
                live_cmu,
                13,
                "Cannot continue",
                "Shift out of Reverse and into Park before continuing.",
            );
        } else {
            report_error(
                state,
                live_cmu,
                1,
                "Could not start Boot Menu",
                &err.to_string(),
            );
        }
        return Err(err);
    }
    Ok(())
}

fn launch_recovery_in_process(
    args: &OemPromptArgs,
    live_cmu: bool,
    rec: &RecoveryPayloads,
    action: Stage2OverlayAction,
    choice: &str,
    log: &mut UsbLog,
) -> Result<()> {
    // Keep Renesas VIP MCU active-mode ~7 s watchdog alive across /dev/ffx00 snapshot,
    // .mzd extraction, SHA-256 verification, and Boot Menu initrd packing.
    let vip_guard = live_cmu
        .then(VipHeartbeatGuard::start_best_effort)
        .flatten();

    let emmc_user_dev = live_cmu.then_some(Path::new(DEFAULT_EMMC_USER_DEV));
    let extracted = read_dynamic_stock_toob_snapshot(
        Path::new("/dev/ffx00"),
        &args.usb_dir,
        Path::new("/dev/mmcblk0boot1"),
        emmc_user_dev,
        log,
    )?;
    let stock_initrd = extracted
        .initrd
        .as_deref()
        .context("Stock TOOB image has no type=1 initrd for Boot Menu overlay")?;

    // Extract & SHA-256-verify boot/kexec.ko and boot/recovery.cpio.* directly from the `.mzd`,
    // then drop the open `.mzd` file descriptor BEFORE quiescing storage!
    let (ko_bytes, ov_bytes) = {
        let cancel = AtomicBool::new(false);
        let mut reader = MzdBundleReader::open(&rec.bundle_path)
            .map_err(|e| anyhow::anyhow!("open {}: {e}", rec.bundle_path.display()))?;
        let ko = reader
            .read_entry_bounded(
                rec.kexec_module_rel.as_str(),
                MAX_STAGED_JUMP_MODULE_BYTES,
                &cancel,
            )
            .map_err(|e| anyhow::anyhow!("read {}: {e}", rec.kexec_module_rel))?;
        if Sha256::hash_bytes(&ko) != rec.kexec_module_sha256 {
            bail!("kexec_module_sha256_mismatch");
        }
        if !module_supports_glk2_cached(&ko) || !module_supports_stock_pid1(&ko) {
            bail!(
                "{} lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers",
                rec.kexec_module_rel
            );
        }
        let ov = reader
            .read_entry_bounded(rec.recovery_rel.as_str(), MAX_STAGE2_OVERLAY_BYTES, &cancel)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", rec.recovery_rel))?;
        if Sha256::hash_bytes(&ov) != rec.recovery_sha256 {
            bail!("recovery_overlay_sha256_mismatch");
        }
        (ko, ov)
    };

    let s2_res = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd,
        factory_sector0: &extracted.factory_sector0,
        stage2_overlay: &ov_bytes,
        action,
        expected_stock_sha256: None,
    })
    .map_err(|e| anyhow::anyhow!("build Boot Menu initrd: {e}"))?;

    let patched_cmdline = patch_cmdline_for_stage2_menu(&extracted.cmdline, false);
    let plan = plan_stock_kexec(StockKexecInputs {
        zimage: extracted.zimage,
        initrd: Some(s2_res.initrd),
        cmdline: patched_cmdline,
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: Some(s2_res.initrd_sha256),
    })
    .map_err(|e| anyhow::anyhow!("plan kexec-stock: {e}"))?;

    log.log(format!("OEM_RECOVERY_DIRECT_EXEC: choice={choice}"));
    log.flush();
    if live_cmu {
        sync_fs();
    }

    // Strictly stop and join VIP keepalive (closing /dev/spidev1.0) before SYS_init_module!
    if let Some(guard) = vip_guard {
        let _ = guard.stop_and_join();
    }

    // Zero-Brick Invariant #6: unconditionally restore eMMC EXT_CSD[179] PARTITION_ACCESS = 0
    // (user area) before jumping back into Stock 3.0.35.
    if live_cmu {
        let switched = switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))
            .map_err(|e| anyhow::anyhow!("restore eMMC PARTITION_ACCESS=0 before kexec: {e}"))?;
        if !switched {
            bail!(
                "cannot restore eMMC PARTITION_ACCESS=0 before kexec: {} not found",
                DEFAULT_EMMC_USER_DEV
            );
        }
    }

    // FMVSS 111: re-check Reverse gear immediately before SYS_init_module (closing TOCTOU window
    // across /dev/ffx00 snapshot, .mzd extraction, initrd build, and sync_fs).
    if is_reverse_engaged(None, &args.root, live_cmu) {
        return Err(exit_err(13, "OEM_INSTALL_REFUSED: reverse_engaged"));
    }

    let cfg = PlatformConfig {
        quiesce_mount_path: args.usb_dir.clone(),
        ..PlatformConfig::default()
    };
    let mut plat = native_platform(cfg);

    execute_stock_pid1_via_module(
        &plan,
        Path::new(rec.kexec_module_rel.as_str()),
        &ko_bytes,
        plat.as_mut(),
    )
    .map_err(|err| anyhow::anyhow!("in-process kexec-stock failed: {err}"))?;
    Ok(())
}

/// Dynamically size and read the factory Stock TOOB snapshot from `ffx_dev` by probing live
/// device capacity and parsing Sector 0 `Ffx00Layout` (supporting 74.00.324A's `7,784` sectors,
/// 4A ADR 74.00.333A's `7,786` sectors, and any other valid Mazda Gen-1 geometry without
/// hardcoded sector counts).
pub(crate) fn read_dynamic_stock_toob_snapshot(
    ffx_dev: &Path,
    usb_dir: &Path,
    boot1_dev: &Path,
    emmc_user_dev: Option<&Path>,
    log: &mut UsbLog,
) -> Result<ExtractedToobStock> {
    let total_bytes = probe_ffx00_size_bytes(ffx_dev)
        .map_err(|e| anyhow::anyhow!("probe {} size: {e}", ffx_dev.display()))?;
    let total_sectors = u32::try_from(total_bytes / TOOB_SECTOR_SIZE as u64)
        .context("ffx00 sector count overflow")?;

    let live_s0 = read_ro_prefix_exact(ffx_dev, TOOB_SECTOR_SIZE)
        .map_err(|e| anyhow::anyhow!("read {} sector 0: {e}", ffx_dev.display()))?;

    let (layout, spliced_s0) = match validate_factory_sector0_for_total(&live_s0, total_sectors) {
        Ok((_, layout)) => (layout, None),
        Err(_) => {
            let s0 = recover_factory_sector0(usb_dir, boot1_dev, emmc_user_dev, total_sectors)?
                .context("missing_factory_sector0_for_non_stock_ffx00")?;
            let (_, layout) = validate_factory_sector0_for_total(&s0, total_sectors)
                .map_err(|e| anyhow::anyhow!("invalid recovered factory sector 0: {e}"))?;
            (layout, Some(s0))
        }
    };

    let mut stock_img = read_ro_prefix_exact(ffx_dev, layout.stock_embed_bytes())
        .map_err(|e| anyhow::anyhow!("read {} snapshot: {e}", ffx_dev.display()))?;
    if let Some(s0) = spliced_s0 {
        stock_img[..TOOB_SECTOR_SIZE].copy_from_slice(&s0);
        log.log("OEM_FACTORY_BACKUP: spliced_verified_sector0");
    }
    extract_stock_from_toob_bytes(&stock_img)
        .map_err(|e| anyhow::anyhow!("extract Stock TOOB snapshot: {e}"))
}

/// RAII unwind fallback restoring eMMC `EXT_CSD[179] PARTITION_ACCESS = 0` (user area) after
/// any `/dev/mmcblk0boot1` read (Zero-Brick Invariant #6). Call [`Self::restore_now`] on the
/// normal return path to propagate restore failures loudly; `Drop` handles unwinds only.
struct EmmcUserAreaGuard<'a>(Option<&'a Path>);

impl EmmcUserAreaGuard<'_> {
    fn restore_now(mut self) -> Result<()> {
        if let Some(dev) = self.0.take() {
            let switched = switch_emmc_to_user_area(dev).map_err(|e| {
                anyhow::anyhow!(
                    "restore eMMC user area ({}) after boot1 read: {e}",
                    dev.display()
                )
            })?;
            if !switched {
                bail!(
                    "restore eMMC user area ({}) after boot1 read: device missing",
                    dev.display()
                );
            }
        }
        Ok(())
    }
}

impl Drop for EmmcUserAreaGuard<'_> {
    fn drop(&mut self) {
        if let Some(dev) = self.0.take() {
            match switch_emmc_to_user_area(dev) {
                Ok(true) => {}
                Ok(false) => eprintln!(
                    "mzd-bootstrap: WARN: restore eMMC user area ({}) on unwind: device missing",
                    dev.display()
                ),
                Err(e) => eprintln!(
                    "mzd-bootstrap: WARN: restore eMMC user area ({}) on unwind failed: {e}",
                    dev.display()
                ),
            }
        }
    }
}

/// Recover a canonically validated 512 B factory Stock Sector 0 from USB recovery backup
/// or the mirrored A/B `MZF1` anchor on `boot1` via `mzd-option-a2-ffx00`.
pub(crate) fn recover_factory_sector0(
    usb_dir: &Path,
    boot1_dev: &Path,
    emmc_user_dev: Option<&Path>,
    total_sectors: u32,
) -> Result<Option<[u8; TOOB_SECTOR_SIZE]>> {
    for cand in [
        usb_dir.join(RECOVERY_DIR_NAME).join(RECOVERY_SECTOR0_FILE),
        usb_dir.join("factory-sector0.bin"),
    ] {
        if is_regular_non_symlink(&cand)
            && let Ok(bytes) = read_regular_bounded(&cand, TOOB_SECTOR_SIZE as u64)
            && let Ok(arr) = <[u8; TOOB_SECTOR_SIZE]>::try_from(bytes.as_slice())
            && validate_factory_sector0_for_total(&arr, total_sectors).is_ok()
        {
            return Ok(Some(arr));
        }
    }
    let emmc_restore = EmmcUserAreaGuard(emmc_user_dev);
    let recovered = read_mzf1_anchor(boot1_dev)
        .ok()
        .flatten()
        .map(|load| load.anchor.factory_sector0)
        .filter(|s0| validate_factory_sector0_for_total(s0, total_sectors).is_ok());
    emmc_restore.restore_now()?;
    Ok(recovered)
}

fn fallthrough_user_msg(reason: &FallthroughReason) -> &'static str {
    match reason {
        FallthroughReason::BundleOpen(_) => "OS bundle on USB is missing or invalid.",
        FallthroughReason::Integrity(_) => "OS bundle failed integrity verification.",
        FallthroughReason::ReverseEngaged | FallthroughReason::ReverseProbeFailed(_) => {
            "Shift out of Reverse and try again."
        }
        FallthroughReason::EscapeHatchTriggered(_) | FallthroughReason::EscapeProbeFailed(_) => {
            "Boot was canceled."
        }
        FallthroughReason::StorageQuiesceFailed(_)
        | FallthroughReason::KernelStagingFailed(_)
        | FallthroughReason::KexecFailed(_) => "USB drive could not be prepared for boot.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_kexec::toob::TOOB_MAGIC;
    use option_a2_ffx00::FFX00_TOTAL_SECTORS;
    use option_a2_ffx00::mzf1::{MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor};
    use option_a2_ffx00::preflight::MIN_BOOT1_BYTES;
    use option_a2_ffx00::sha256::Digest;
    use std::fs;

    fn sample_factory_sector0_with_end(end_sector_excl: u32) -> [u8; TOOB_SECTOR_SIZE] {
        // Entry 0: type=0 kernel [1..end-2)
        // Entry 1: type=1 initrd [end-2..end-1)
        // Entry 2: type=2 cmdline [end-1..end)
        let mut s0 = [0u8; TOOB_SECTOR_SIZE];
        s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        s0[4..8].copy_from_slice(&3u32.to_le_bytes());
        let k_secs = end_sector_excl - 3;
        // Entry 0 (kernel)
        let e0 = 64;
        s0[e0..e0 + 4].copy_from_slice(&0u32.to_le_bytes());
        s0[e0 + 4..e0 + 8].copy_from_slice(&20u32.to_le_bytes());
        s0[e0 + 8..e0 + 12].copy_from_slice(&(k_secs * 512).to_le_bytes());
        s0[e0 + 12..e0 + 16].copy_from_slice(&1u32.to_le_bytes());
        s0[e0 + 16..e0 + 20].copy_from_slice(&k_secs.to_le_bytes());
        // Entry 1 (initrd)
        let e1 = 84;
        s0[e1..e1 + 4].copy_from_slice(&1u32.to_le_bytes());
        s0[e1 + 4..e1 + 8].copy_from_slice(&20u32.to_le_bytes());
        s0[e1 + 8..e1 + 12].copy_from_slice(&512u32.to_le_bytes());
        s0[e1 + 12..e1 + 16].copy_from_slice(&(end_sector_excl - 2).to_le_bytes());
        s0[e1 + 16..e1 + 20].copy_from_slice(&1u32.to_le_bytes());
        // Entry 2 (cmdline)
        let e2 = 104;
        s0[e2..e2 + 4].copy_from_slice(&2u32.to_le_bytes());
        s0[e2 + 4..e2 + 8].copy_from_slice(&20u32.to_le_bytes());
        s0[e2 + 8..e2 + 12].copy_from_slice(&64u32.to_le_bytes());
        s0[e2 + 12..e2 + 16].copy_from_slice(&(end_sector_excl - 1).to_le_bytes());
        s0[e2 + 16..e2 + 20].copy_from_slice(&1u32.to_le_bytes());
        s0
    }

    fn write_synthetic_ffx00(path: &Path, end_sector_excl: u32) -> Result<[u8; TOOB_SECTOR_SIZE]> {
        let s0 = sample_factory_sector0_with_end(end_sector_excl);
        let mut img = vec![0xfeu8; (FFX00_TOTAL_SECTORS as usize) * TOOB_SECTOR_SIZE];
        img[..TOOB_SECTOR_SIZE].copy_from_slice(&s0);
        // Valid ARM32 zImage magic at sector 1 + 0x24
        let k_off = TOOB_SECTOR_SIZE;
        img[k_off + 0x24..k_off + 0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
        // Valid gzip initrd magic at sector (end-2)
        let ir_off = ((end_sector_excl - 2) as usize) * TOOB_SECTOR_SIZE;
        img[ir_off..ir_off + 4].copy_from_slice(&[0x1f, 0x8b, 0x08, 0x00]);
        // NUL-terminated cmdline at sector (end-1)
        let cmd_off = ((end_sector_excl - 1) as usize) * TOOB_SECTOR_SIZE;
        let cmd = b"console=ttymxc1,115200 root=/dev/mmcblk0\0";
        img[cmd_off..cmd_off + cmd.len()].copy_from_slice(cmd);
        fs::write(path, &img)?;
        Ok(s0)
    }

    #[test]
    fn dynamic_stock_toob_snapshot_handles_74_324a_and_4a_adr_74_333a() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-dyn-toob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let mut log = UsbLog::new(dir.clone(), false, true, None);
        let missing_boot1 = dir.join("no-boot1.img");

        // 74.00.324A (7,784 sectors) AND 4A ADR 74.00.333A (7,786 sectors) both extract cleanly!
        for end_sectors in [7_784u32, 7_786u32] {
            let ffx = dir.join(format!("ffx00-{end_sectors}.bin"));
            let s0 = write_synthetic_ffx00(&ffx, end_sectors)?;
            let ext = read_dynamic_stock_toob_snapshot(&ffx, &dir, &missing_boot1, None, &mut log)?;
            assert_eq!(ext.factory_sector0, s0);
            assert_eq!(
                ext.zimage.len(),
                ((end_sectors - 3) as usize) * TOOB_SECTOR_SIZE
            );
            assert_eq!(ext.cmdline, "console=ttymxc1,115200 root=/dev/mmcblk0");
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn canonical_mzf1_recovery_enforces_crc_version_and_slot_fallback() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-mzf1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        let s0 = sample_factory_sector0_with_end(7_786);
        let anchor = Mzf1Anchor::new(s0, Digest([0xaa; 32]), 0x00)
            .map_err(|e| anyhow::anyhow!("build Mzf1Anchor: {e}"))?;
        let encoded = anchor.encode();

        let boot1_path = dir.join("boot1.img");
        let emmc_user_path = dir.join("mmcblk0.img");
        fs::write(&emmc_user_path, vec![0u8; TOOB_SECTOR_SIZE])?;
        let (off_a, off_b) = (MZF1_SLOT_A_OFFSET as usize, MZF1_SLOT_B_OFFSET as usize);
        let mut boot1 = vec![0u8; MIN_BOOT1_BYTES as usize];
        boot1[off_a..off_a + encoded.len()].copy_from_slice(&encoded);
        boot1[off_b..off_b + encoded.len()].copy_from_slice(&encoded);
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(
            recover_factory_sector0(
                &dir,
                &boot1_path,
                Some(&emmc_user_path),
                FFX00_TOTAL_SECTORS
            )?,
            Some(s0)
        );

        // Missing or short eMMC user-area device must fail loudly after touching boot1.
        let missing_emmc = dir.join("missing-mmcblk0.img");
        assert!(
            recover_factory_sector0(&dir, &boot1_path, Some(&missing_emmc), FFX00_TOTAL_SECTORS)
                .is_err(),
            "missing emmc_user_dev must fail loudly"
        );
        let short_emmc = dir.join("short-mmcblk0.img");
        fs::write(&short_emmc, [0u8; 16])?;
        assert!(
            recover_factory_sector0(&dir, &boot1_path, Some(&short_emmc), FFX00_TOTAL_SECTORS)
                .is_err(),
            "short/unreadable emmc_user_dev must fail loudly"
        );

        // Torn Slot A (bad version=0) must fall back cleanly to valid Slot B.
        boot1[off_a + 4..off_a + 8].copy_from_slice(&0u32.to_le_bytes());
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(
            recover_factory_sector0(
                &dir,
                &boot1_path,
                Some(&emmc_user_path),
                FFX00_TOTAL_SECTORS
            )?,
            Some(s0)
        );

        // Corrupt Slot B's CRC-32 as well -> must fail closed (None).
        let crc_pos = off_b + encoded.len() - 1;
        boot1[crc_pos] ^= 0xff;
        fs::write(&boot1_path, &boot1)?;
        assert_eq!(
            recover_factory_sector0(
                &dir,
                &boot1_path,
                Some(&emmc_user_path),
                FFX00_TOTAL_SECTORS
            )?,
            None
        );

        // Invalid USB factory-sector0.bin rejected; valid accepted.
        let mut bad_s0 = s0;
        bad_s0[76..80].copy_from_slice(&8192u32.to_le_bytes());
        fs::write(dir.join("factory-sector0.bin"), bad_s0)?;
        assert_eq!(
            recover_factory_sector0(
                &dir,
                &boot1_path,
                Some(&emmc_user_path),
                FFX00_TOTAL_SECTORS
            )?,
            None
        );

        fs::write(dir.join("factory-sector0.bin"), s0)?;
        assert_eq!(
            recover_factory_sector0(
                &dir,
                &boot1_path,
                Some(&emmc_user_path),
                FFX00_TOTAL_SECTORS
            )?,
            Some(s0)
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn execute_choice_blocks_incompatible_stock_kernel_and_unknown_mtd_across_try_and_install()
    -> Result<()> {
        use super::super::SessionLifecycle;

        let dir = std::env::temp_dir().join(format!("mzd-bs-gates-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("root");
        let usb = dir.join("usb");
        fs::create_dir_all(root.join("proc"))?;
        fs::create_dir_all(root.join("dev"))?;
        fs::create_dir_all(&usb)?;

        let dummy_mzd = usb.join("demo.mzd");
        fs::write(&dummy_mzd, b"dummy")?;
        let args = OemPromptArgs {
            usb_dir: usb.clone(),
            root: root.clone(),
            work_dir: Some(dir.clone()),
            lock_dir: None,
            port: 0,
            timeout_s: 1,
            no_remount: true,
            no_reboot: true,
        };
        let bundle = BundleInfo {
            bundle_path: Some(dummy_mzd.clone()),
            watch_path: dummy_mzd,
            os_label: "Demo OS".to_string(),
            clean_name: "Demo".to_string(),
            mode: "usb".to_string(),
            bundle_count: None,
            resume_op: None,
            resume_stage: None,
            allow_install: true,
            recovery: None,
        };

        let make_state = || {
            Arc::new(Mutex::new(PromptState {
                token: "0123456789abcdef0123456789abcdef".to_string(),
                cfg_json: "{}".to_string(),
                usb_dir: usb.clone(),
                watch_path: usb.join("demo.mzd"),
                work_dir: dir.clone(),
                root: root.clone(),
                allow_install: true,
                rev_fail_closed: false,
                js_fetched: false,
                lifecycle: SessionLifecycle::Active,
                choice: None,
                error: None,
                error_ack: false,
            }))
        };

        // 1. Incompatible older Stock kernel (v59 shifted printk) refused on BOTH Try & Install/Menu.
        fs::write(
            root.join("proc/kallsyms"),
            "80340000 T printk\n8004f3e4 T __arm_ioremap\n",
        )?;
        for choice in ["try", "install", "menu"] {
            let st = make_state();
            let mut log = UsbLog::new(usb.clone(), false, true, None);
            assert!(execute_choice(&args, false, &bundle, choice, &st, &mut log).is_err());
            let err = st.lock().unwrap().error.clone().expect("calm prompt error");
            assert_eq!(err.title, STOCK_KERNEL_UPDATE_TITLE);
            assert_eq!(err.message, STOCK_KERNEL_UPDATE_MSG);
        }

        // 2. Compatible 74.x kernel + unrecognized SPI-NOR mtd0..mtd3 refused on BOTH Try & Install.
        fs::write(
            root.join("proc/kallsyms"),
            "8004c3a4 T smp_send_stop\n\
             8004f0d8 T setup_mm_for_reboot\n\
             8004f174 T __iounmap\n\
             8004f3e4 T __arm_ioremap\n\
             800509cc T v7_flush_kern_cache_all\n\
             80051324 t l2x0_disable\n\
             80051374 t l2x0_flush_all\n\
             801adf10 T __copy_from_user\n\
             80350534 T printk\n",
        )?;
        fs::write(root.join("dev/mtd0"), vec![0xaa; 64 * 1024])?;
        fs::write(root.join("dev/mtd1"), [0xffu8; 4])?;
        fs::write(root.join("dev/mtd2"), vec![0xbb; 128 * 1024])?;
        fs::write(root.join("dev/mtd3"), vec![0xcc; 128 * 1024])?;
        for choice in ["try", "install"] {
            let st = make_state();
            let mut log = UsbLog::new(usb.clone(), false, true, None);
            assert!(execute_choice(&args, false, &bundle, choice, &st, &mut log).is_err());
            let err = st.lock().unwrap().error.clone().expect("calm prompt error");
            assert_eq!(err.title, BOOTLOADER_REFUSED_TITLE);
            assert_eq!(err.message, BOOTLOADER_REFUSED_MSG);
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
