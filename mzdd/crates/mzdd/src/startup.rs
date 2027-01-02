// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous early hardware probing, `EngineConfig` assembly, and LVDS atomic handles for `mzdd`.

use crate::cli::{resolve_guest_storage_config, resolve_two_stage_lifecycle_caps, CliArgs};
use crate::lvds_sync::compute_lvds_sleep_dark;
use crate::path_a::{
    cmdline_has_live_usb, cmdline_requests_skip_menu, is_p3_persist_active, path_a_p4_has_os_meta,
    query_p3_persist_avail_bytes, BOOT_MENU_RAN_MARKER, PATH_A_PERSIST_MNT,
};
use mzd_hal_mazda_gen1::vip::format_hw_command_wire_hex;
use mzdd_core::engine::{BootLifecycleConfig, EngineConfig, EngineHardwareCaps, MzdCoreEngine};
use mzdd_core::power::{verify_stock_backup, PowerConfig};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::tuner::OemBusTxPolicy;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32};
use std::sync::Arc;

pub(crate) struct HardwareProbe {
    pub(crate) init_rev: bool,
    pub(crate) init_acc: bool,
    pub(crate) boot1_bytes: u64,
    #[cfg(target_os = "linux")]
    pub(crate) bt_coex_synced: bool,
}

pub(crate) struct PlatformInstallMode {
    pub(crate) live_usb: bool,
    pub(crate) p3_persist_active: bool,
    pub(crate) path_a_installed: bool,
}

pub(crate) struct LvdsAtomics {
    pub(crate) desired_pwm: Arc<AtomicU16>,
    pub(crate) stealth_dark: Arc<AtomicBool>,
    pub(crate) wake_gen: Arc<AtomicU32>,
    pub(crate) sleep_on_stop: Arc<AtomicBool>,
}

impl LvdsAtomics {
    pub(crate) fn from_engine(engine: &MzdCoreEngine) -> Self {
        Self {
            desired_pwm: Arc::new(AtomicU16::new(engine.effective_lvds_pwm())),
            stealth_dark: Arc::new(AtomicBool::new(compute_lvds_sleep_dark(
                engine.power.display_power_mode(),
                engine.dual_rev.is_effective_reverse(),
                engine.backlight.is_power_sleep_fading_out(),
            ))),
            wake_gen: Arc::new(AtomicU32::new(0)),
            sleep_on_stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Step 1 (< 1 ms): synchronous hardware GPIO43 Reverse + GPIO106 ACC probe + boot1 size +
/// best-effort coex reset.
pub(crate) fn probe_boot_hardware() -> HardwareProbe {
    #[cfg(target_os = "linux")]
    {
        let coex_ok = mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(false);
        HardwareProbe {
            init_rev: mzd_hal_mazda_gen1::vip::linux::probe_reverse_gpio(),
            init_acc: mzd_hal_mazda_gen1::vip::linux::probe_acc_on(),
            boot1_bytes: mzd_hal_mazda_gen1::linux_hw::detect_boot1_bytes(),
            bt_coex_synced: coex_ok,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        HardwareProbe {
            init_rev: false,
            init_acc: true,
            boot1_bytes: 0,
        }
    }
}

pub(crate) fn build_engine_config(
    cli: &CliArgs,
    probe: &HardwareProbe,
) -> (EngineConfig, PlatformInstallMode) {
    let proc_cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let live_usb = cmdline_has_live_usb(&proc_cmdline);
    let p3_persist_active = !live_usb && is_p3_persist_active();
    let p3_avail_bytes = if p3_persist_active {
        query_p3_persist_avail_bytes()
    } else {
        None
    };
    let (guest_storage_backing, guest_storage_quota_bytes) =
        resolve_guest_storage_config(live_usb, p3_persist_active, p3_avail_bytes);
    let path_a_installed = path_a_p4_has_os_meta();
    let (stock_ok, can_reboot_stock) = resolve_two_stage_lifecycle_caps(
        live_usb,
        path_a_installed,
        verify_stock_backup(&cli.stock_backup),
    );
    let menu_already_ran =
        Path::new(BOOT_MENU_RAN_MARKER).exists() || cmdline_requests_skip_menu(&proc_cmdline);
    if live_usb {
        eprintln!(
            "mzdd: Live-USB Try mode active (MzdFlags::LIVE_USB=1; RAM-only zero-write; USB bundle probe suppressed)"
        );
    } else if p3_persist_active {
        eprintln!(
            "mzdd: Path A mmcblk0p3 ext4 persistence active at {PATH_A_PERSIST_MNT} (quota={} MiB)",
            guest_storage_quota_bytes / (1024 * 1024)
        );
    }
    if !cli.oem_tx.bcm_live_tx {
        eprintln!("mzdd: MZD_BCM_LIVE_TX=0 kill-switch active (vehicle settings read-only)");
    }
    let oem_policy = if cli.oem_tx.hud_live_tx_override {
        eprintln!("mzdd: MZD_HUD_LIVE_TX=1 opt-in bench/test override active");
        OemBusTxPolicy {
            hud_support: mzd_protocol::CapabilitySupport::Verified,
            hud_live_tx: true,
            bcm_live_tx: cli.oem_tx.bcm_live_tx,
        }
    } else {
        OemBusTxPolicy {
            bcm_live_tx: cli.oem_tx.bcm_live_tx,
            ..OemBusTxPolicy::default()
        }
    };
    let cfg = EngineConfig {
        board_id: "mazda-gen1-cmu".to_string(),
        bt_adapter_name: cli.bt_adapter_name.clone(),
        bose_amp: cli.bose_amp,
        hw: EngineHardwareCaps {
            has_backup_camera: true,
            has_hud: cli.oem_tx.hud_live_tx_override,
            hud_live_tx_forced: cli.oem_tx.hud_live_tx_override,
        },
        region: cli.region,
        boot1_bytes: probe.boot1_bytes,
        allow_sim_inject: false, // STRICT: 0x0F00 ALWAYS returns AckStatus::Unsupported on hardware!
        virtual_cmu_profile: false,
        guest_storage_path: cli.guest_dir.to_string_lossy().into_owned(),
        guest_storage_backing,
        guest_storage_quota_bytes,
        hw_prefs_path: Some(cli.prefs_file.clone()),
        power: PowerConfig {
            prewake_enabled: cli.prewake.enabled,
            prewake_timeout_ms: cli.prewake.timeout_ms,
            init_acc_on: probe.init_acc,
        },
        oem_policy,
        stock_backup_verified: stock_ok,
        boot: BootLifecycleConfig {
            can_reboot_stock,
            live_usb,
            two_stage_installed: Some(path_a_installed),
            boot_menu_already_ran: menu_already_ran,
        },
        bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
    };
    let mode = PlatformInstallMode {
        live_usb,
        p3_persist_active,
        path_a_installed,
    };
    (cfg, mode)
}

/// Export canonical BT alias BEFORE binding `state.shm`/`hal.sock` so `mzd-init`'s readiness
/// barrier guarantees `/run/mzd-init/bt-name` exists before optional declarative sidecars start.
pub(crate) fn export_bt_alias_before_bind(bt_adapter_name: &str) {
    #[cfg(target_os = "linux")]
    if let Err(e) = crate::bt_worker::export_bt_adapter_name_atomic(
        Path::new(crate::bt_worker::RUNTIME_BT_NAME_FILE),
        bt_adapter_name,
    ) {
        eprintln!(
            "mzdd: failed to export canonical BT alias '{bt_adapter_name}' to {}: {e}",
            crate::bt_worker::RUNTIME_BT_NAME_FILE
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = bt_adapter_name;
}

/// Construct [`MzdCoreEngine`] and seed initial `/dev/rtc0` boot observation on Linux.
pub(crate) fn init_engine_with_rtc(
    cfg: EngineConfig,
    dual_rev: Arc<DualSourceReverse>,
) -> MzdCoreEngine {
    #[cfg(target_os = "linux")]
    {
        let mut engine = MzdCoreEngine::new(cfg, dual_rev);
        if let Some(rtc_obs) = mzd_hal_mazda_gen1::linux_hw::read_rtc0_observation(0) {
            engine.flight.record(
                0,
                "time",
                &format!(
                    "rtc0_boot valid={} utc_ms={:?}",
                    rtc_obs.valid, rtc_obs.utc_ms
                ),
            );
            let _ = engine.time_sources.record(rtc_obs);
        }
        engine
    }
    #[cfg(not(target_os = "linux"))]
    {
        MzdCoreEngine::new(cfg, dual_rev)
    }
}
