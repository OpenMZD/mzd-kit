// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI argument / environment parsing and boot capability path resolvers for `mzdd`.

use crate::bt_worker::resolve_bt_adapter_name;
use mzd_hal_mazda_gen1::vip_capture::{
    VipCaptureConfig, VipUnthrottledFilter, DEFAULT_VIP_CAPTURE_MAX_BYTES,
    DEFAULT_VIP_CAPTURE_THROTTLE_MS,
};
use mzd_protocol::{
    runtime_dir, GuestStorageBacking, VehicleRegion, ENV_GUEST_DIR, MAX_POWER_HOLD_MS,
};
use mzdd_core::power::{DEFAULT_STOCK_BACKUP_PATH, PREWAKE_DEFAULT_HOLD_MS};
use std::path::{Path, PathBuf};

pub(crate) const RUNTIME_STOCK_BACKUP_FALLBACK: &str = "/run/mzd-boot/ffx00-stock.bin";
pub(crate) const P3_GUEST_QUOTA_CAP_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const P3_GUEST_QUOTA_FALLBACK_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DEFAULT_GUEST_QUOTA_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct PrewakeCli {
    pub(crate) enabled: bool,
    pub(crate) timeout_ms: u64,
}

pub(crate) struct OemTxCliFlags {
    pub(crate) hud_live_tx_override: bool,
    pub(crate) bcm_live_tx: bool,
}

pub(crate) struct CliArgs {
    pub(crate) run_dir: PathBuf,
    pub(crate) guest_dir: PathBuf,
    pub(crate) prefs_file: PathBuf,
    pub(crate) bose_amp: bool,
    pub(crate) prewake: PrewakeCli,
    pub(crate) region: VehicleRegion,
    pub(crate) stock_backup: PathBuf,
    pub(crate) gnss_dev: Option<PathBuf>,
    pub(crate) vip_capture: Option<VipCaptureConfig>,
    pub(crate) bt_adapter_name: String,
    pub(crate) oem_tx: OemTxCliFlags,
}

struct RawCliOpts {
    run_dir: PathBuf,
    guest_dir: PathBuf,
    prefs_file: PathBuf,
    bose_amp: bool,
    env_prewake: Option<String>,
    env_prewake_timeout: Option<String>,
    cli_prewake_override: Option<bool>,
    cli_prewake_timeout: Option<String>,
    region: VehicleRegion,
    stock_backup_explicit: Option<PathBuf>,
    gnss_dev_raw: Option<String>,
    vip_capture_path: Option<PathBuf>,
    vip_capture_unthrottled: Option<String>,
    vip_capture_max_bytes: Option<u64>,
    vip_capture_throttle_ms: Option<u64>,
    bt_name_cli: Option<String>,
    oem_tx: OemTxCliFlags,
}

pub(crate) fn default_prefs_file() -> PathBuf {
    std::env::var_os("MZD_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("hw-prefs.cfg"))
        .unwrap_or_else(|| PathBuf::from("/var/lib/mzd/system/hw-prefs.cfg"))
}

/// Resolve the `--camera-boot-mode` token (`standard`, `progressive`, `auto-standard`, or
/// `auto-progressive`) from `hw-prefs.cfg`, treating a missing file as defaults.
pub(crate) fn resolve_camera_boot_mode(prefs_path: &Path) -> std::io::Result<&'static str> {
    use mzd_protocol::CameraMode;
    let prefs = match mzdd_core::prefs::HwPrefs::load_file(prefs_path, 63) {
        Ok(prefs) => prefs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e),
    };
    Ok(match prefs.camera_mode {
        CameraMode::Standard => "standard",
        CameraMode::Progressive => "progressive",
        CameraMode::Auto if prefs.camera_ever_detected => "auto-progressive",
        CameraMode::Auto => "auto-standard",
    })
}

impl RawCliOpts {
    fn from_env() -> Self {
        let run_dir = runtime_dir();
        let guest_dir = std::env::var_os(ENV_GUEST_DIR)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/mzd/guest/default"));
        let prefs_file = default_prefs_file();
        let bose_amp = std::env::var("MZD_BOSE_AMP")
            .map(|v| v != "0")
            .unwrap_or(true);
        let env_prewake = std::env::var("MZD_ENABLE_PREWAKE")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let env_prewake_timeout = std::env::var("MZD_PREWAKE_TIMEOUT_MS")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let region = std::env::var("MZD_REGION")
            .map(|v| parse_region_str(&v))
            .unwrap_or(VehicleRegion::Unknown);
        let gnss_dev_raw = std::env::var("MZD_GNSS_DEV")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let vip_capture_path = std::env::var_os("MZD_VIP_CAPTURE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let vip_capture_unthrottled = std::env::var("MZD_VIP_CAPTURE_UNTHROTTLED")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let vip_capture_max_bytes = std::env::var("MZD_VIP_CAPTURE_MAX_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        let vip_capture_throttle_ms = std::env::var("MZD_VIP_CAPTURE_THROTTLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        let hud_live_tx_override = std::env::var("MZD_HUD_LIVE_TX")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
            .unwrap_or(false);
        let bcm_live_tx = !std::env::var("MZD_BCM_LIVE_TX")
            .map(|v| matches!(v.trim(), "0" | "false" | "FALSE"))
            .unwrap_or(false);

        Self {
            run_dir,
            guest_dir,
            prefs_file,
            bose_amp,
            env_prewake,
            env_prewake_timeout,
            cli_prewake_override: None,
            cli_prewake_timeout: None,
            region,
            stock_backup_explicit: None,
            gnss_dev_raw,
            vip_capture_path,
            vip_capture_unthrottled,
            vip_capture_max_bytes,
            vip_capture_throttle_ms,
            bt_name_cli: None,
            oem_tx: OemTxCliFlags {
                hud_live_tx_override,
                bcm_live_tx,
            },
        }
    }

    fn apply_args(&mut self, mut it: impl Iterator<Item = String>) {
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--run-dir" => {
                    if let Some(v) = it.next() {
                        self.run_dir = PathBuf::from(v);
                    }
                }
                "--guest-dir" | "--data-dir" => {
                    if let Some(v) = it.next() {
                        self.guest_dir = PathBuf::from(v);
                    }
                }
                "--prefs-file" => {
                    if let Some(v) = it.next() {
                        self.prefs_file = PathBuf::from(v);
                    }
                }
                "--bose" => self.bose_amp = true,
                "--standard" => self.bose_amp = false,
                "--enable-prewake" => self.cli_prewake_override = Some(true),
                "--disable-prewake" => self.cli_prewake_override = Some(false),
                "--prewake-timeout-ms" => self.cli_prewake_timeout = it.next(),
                "--region" => {
                    if let Some(v) = it.next() {
                        self.region = parse_region_str(&v);
                    }
                }
                "--stock-backup" => {
                    if let Some(v) = it.next().filter(|s| !s.is_empty()) {
                        self.stock_backup_explicit = Some(PathBuf::from(v));
                    }
                }
                "--gnss-dev" => {
                    if let Some(v) = it.next().filter(|s| !s.trim().is_empty()) {
                        self.gnss_dev_raw = Some(v);
                    }
                }
                "--bt-name" => {
                    if let Some(v) = it.next().filter(|s| !s.trim().is_empty()) {
                        self.bt_name_cli = Some(v);
                    }
                }
                _ => self.apply_vip_capture_arg(arg.as_str(), &mut it),
            }
        }
    }

    fn apply_vip_capture_arg(&mut self, arg: &str, it: &mut impl Iterator<Item = String>) {
        match arg {
            "--vip-capture" => {
                if let Some(v) = it.next().filter(|s| !s.is_empty()) {
                    self.vip_capture_path = Some(PathBuf::from(v));
                }
            }
            "--vip-capture-unthrottled" => {
                if let Some(v) = it.next() {
                    self.vip_capture_unthrottled = Some(v);
                }
            }
            "--vip-capture-max-bytes" => {
                if let Some(n) = it.next().and_then(|v| v.trim().parse::<u64>().ok()) {
                    self.vip_capture_max_bytes = Some(n);
                }
            }
            "--vip-capture-throttle-ms" => {
                if let Some(ms) = it.next().and_then(|v| v.trim().parse::<u64>().ok()) {
                    self.vip_capture_throttle_ms = Some(ms);
                }
            }
            _ => {}
        }
    }

    fn finalize(self) -> CliArgs {
        let stock_backup = resolve_stock_backup_path(
            self.stock_backup_explicit,
            Path::new(DEFAULT_STOCK_BACKUP_PATH),
            Path::new(RUNTIME_STOCK_BACKUP_FALLBACK),
        );
        let gnss_dev = resolve_gnss_dev_path(self.gnss_dev_raw.as_deref());
        let vip_capture = build_vip_capture_config(
            self.vip_capture_path,
            self.vip_capture_unthrottled.as_deref(),
            self.vip_capture_max_bytes,
            self.vip_capture_throttle_ms,
        );
        let bt_adapter_name = resolve_bt_adapter_name(self.bt_name_cli.as_deref());
        let (enabled, timeout_ms) = resolve_prewake_config(
            self.env_prewake.as_deref(),
            self.env_prewake_timeout.as_deref(),
            self.cli_prewake_override,
            self.cli_prewake_timeout.as_deref(),
        );
        CliArgs {
            run_dir: self.run_dir,
            guest_dir: self.guest_dir,
            prefs_file: self.prefs_file,
            bose_amp: self.bose_amp,
            prewake: PrewakeCli {
                enabled,
                timeout_ms,
            },
            region: self.region,
            stock_backup,
            gnss_dev,
            vip_capture,
            bt_adapter_name,
            oem_tx: self.oem_tx,
        }
    }
}

pub(crate) fn parse_args() -> CliArgs {
    let mut raw = RawCliOpts::from_env();
    raw.apply_args(std::env::args().skip(1));
    raw.finalize()
}

/// Resolve honest `GuestStorageInfo` backing & quota bytes:
/// - Installed Two-Stage `mmcblk0p4` ext4 persistence (`!live_usb && p3_persist_active`):
///   internal persistent eMMC (`Boot1` wire variant, preserving Protocol v1 ABI) with live
///   `statvfs` available bytes capped at `256 MiB`.
/// - Live-USB Try (`live_usb == true`) or missing `p4` persistence: strictly volatile `Memory`
///   (legacy `boot1` guest-vault persistence is retired).
pub(crate) fn resolve_guest_storage_config(
    live_usb: bool,
    p3_persist_active: bool,
    p3_avail_bytes: Option<u64>,
) -> (GuestStorageBacking, u64) {
    if !live_usb && p3_persist_active {
        let quota = p3_avail_bytes
            .map(|b| b.min(P3_GUEST_QUOTA_CAP_BYTES))
            .unwrap_or(P3_GUEST_QUOTA_FALLBACK_BYTES);
        return (GuestStorageBacking::Boot1, quota);
    }
    (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
}

/// Resolve `(stock_backup_verified, can_reboot_stock)` for Two-Stage cars:
/// - On installed Two-Stage cars (`!live_usb && path_a_installed`), factory Mazda Connect is
///   permanently preserved on kernel-RO `p3:/mzd-boot/factory/` (verified by Stage 2 on install
///   and locked `BD_READ_ONLY` by kernel patch `0010`), so `stock_backup_verified = true` even
///   when legacy Split-TOOB `/lib/stock/ffx00-stock.bin` is absent!
/// - In Live-USB Try mode (`live_usb == true`), `stock_backup_verified` stays `false` (unless a
///   standalone backup file was explicitly supplied) so Try mode never advertises destructive
///   uninstall/install actions, while `can_reboot_stock` stays `true`.
pub(crate) fn resolve_two_stage_lifecycle_caps(
    live_usb: bool,
    path_a_installed: bool,
    file_stock_backup_ok: bool,
) -> (bool, bool) {
    let stock_backup_verified = file_stock_backup_ok || (!live_usb && path_a_installed);
    let can_reboot_stock = live_usb || path_a_installed || file_stock_backup_ok;
    (stock_backup_verified, can_reboot_stock)
}

pub(crate) fn parse_clamped_prewake_timeout_ms(source: &str, raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    match trimmed.parse::<u64>() {
        Ok(ms) if ms > 0 => {
            let max_ms = u64::from(MAX_POWER_HOLD_MS);
            if ms > max_ms {
                eprintln!("mzdd: clamping {source}={ms} ms to MAX_POWER_HOLD_MS={max_ms} ms");
                Some(max_ms)
            } else {
                Some(ms)
            }
        }
        _ => {
            eprintln!(
                "mzdd: ignoring invalid {source}='{raw}' (expected positive ms; keeping {PREWAKE_DEFAULT_HOLD_MS} ms)"
            );
            None
        }
    }
}

/// Resolve `(prewake_enabled, prewake_timeout_ms)` from env vars and CLI overrides.
///
/// Door-Open Stealth Pre-Wake defaults ON (`45_000 ms`, strictly inside `50_000 ms` `MAX_POWER_HOLD_MS`
/// & Mazda Gen-1's `53 s` VIP power-cut ceiling) so cars with `GPIO106 == 1` (`ACC OFF`) warm up
/// silently in the dark, while `init_acc_on == true` boots (normal key-on & bench CMUs) stay
/// completely unaffected (`prewake_boot == false`).
pub(crate) fn resolve_prewake_config(
    env_enable: Option<&str>,
    env_timeout: Option<&str>,
    cli_enable_override: Option<bool>,
    cli_timeout_override: Option<&str>,
) -> (bool, u64) {
    let mut enabled = env_enable.map(|v| v.trim() != "0").unwrap_or(true);
    if let Some(ov) = cli_enable_override {
        enabled = ov;
    }
    let mut timeout_ms = PREWAKE_DEFAULT_HOLD_MS;
    if let Some(raw) = env_timeout.filter(|v| !v.trim().is_empty()) {
        if let Some(ms) = parse_clamped_prewake_timeout_ms("MZD_PREWAKE_TIMEOUT_MS", raw) {
            timeout_ms = ms;
        }
    }
    if let Some(raw) = cli_timeout_override.filter(|v| !v.trim().is_empty()) {
        if let Some(ms) = parse_clamped_prewake_timeout_ms("--prewake-timeout-ms", raw) {
            timeout_ms = ms;
        }
    }
    (enabled, timeout_ms)
}

pub(crate) fn build_vip_capture_config(
    path: Option<PathBuf>,
    unthrottled_spec: Option<&str>,
    max_bytes: Option<u64>,
    throttle_ms: Option<u64>,
) -> Option<VipCaptureConfig> {
    let path = path?;
    let mut cfg = VipCaptureConfig::new(path);
    if let Some(spec) = unthrottled_spec {
        match VipUnthrottledFilter::parse(spec) {
            Ok(filter) => cfg.unthrottled = filter,
            Err(e) => eprintln!("mzdd: ignoring invalid vip-capture-unthrottled '{spec}': {e}"),
        }
    }
    if let Some(bytes) = max_bytes {
        cfg.max_bytes = bytes;
    } else {
        cfg.max_bytes = DEFAULT_VIP_CAPTURE_MAX_BYTES;
    }
    cfg.throttle_ms = throttle_ms.unwrap_or(DEFAULT_VIP_CAPTURE_THROTTLE_MS);
    Some(cfg)
}

pub(crate) fn parse_region_str(raw: &str) -> VehicleRegion {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NA" | "US" | "NORTH_AMERICA" => VehicleRegion::NorthAmerica,
        "EU" | "EUROPE" => VehicleRegion::Europe,
        "JP" | "JAPAN" => VehicleRegion::Japan,
        _ => VehicleRegion::Unknown,
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

/// Resolve the Stock TOOB backup path when `--stock-backup` is omitted: prefer `default_path`
/// (`/lib/stock/ffx00-stock.bin`), falling back to `runtime_fallback`
/// (`/run/mzd-boot/ffx00-stock.bin`, preserved across Path A `switch_root`) when `default_path`
/// is absent and `runtime_fallback` is a regular non-symlink file. Explicit `--stock-backup`
/// always wins verbatim.
pub(crate) fn resolve_stock_backup_path(
    explicit: Option<PathBuf>,
    default_path: &Path,
    runtime_fallback: &Path,
) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if is_regular_non_symlink(default_path) {
        return default_path.to_path_buf();
    }
    if is_regular_non_symlink(runtime_fallback) {
        return runtime_fallback.to_path_buf();
    }
    default_path.to_path_buf()
}

/// Resolve the read-only GNSS UART device path (`--gnss-dev` / `MZD_GNSS_DEV`).
///
/// - Explicit `"none"` / `"off"` / `"disabled"` (case-insensitive) disables the `mzd-gnss` worker.
/// - Any other non-empty explicit value overrides the default path (e.g. PTY or USB GNSS).
/// - When omitted, defaults to Mazda Gen-1 `UART3_GNSS_DEV` on Linux and `None` on non-Linux hosts.
pub(crate) fn resolve_gnss_dev_path(raw: Option<&str>) -> Option<PathBuf> {
    if let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(
            v.to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled" | "false" | "0"
        ) {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    #[cfg(target_os = "linux")]
    {
        Some(PathBuf::from(mzd_hal_mazda_gen1::linux_hw::UART3_GNSS_DEV))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
