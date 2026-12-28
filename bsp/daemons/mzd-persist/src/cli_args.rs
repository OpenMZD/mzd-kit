// SPDX-License-Identifier: GPL-3.0-or-later
//! Command-line flag parsing and usage text for `mzd-persist`.

use mzd_persist::{
    AccessMode, DEFAULT_ACC_OFF_QUIESCE_BUDGET, DEFAULT_BLUEZ_RUNTIME_DIR,
    DEFAULT_CARPLAY_RUNTIME_DIR, DEFAULT_GUEST_RUNTIME_ROOT, DEFAULT_LIVE_USB_MOUNT,
    DEFAULT_MESA_BUILD_ID, DEFAULT_MESA_SHADER_CACHE_DIR, DEFAULT_USB_FAT32_LOCK_FILE,
    DiscoveryConfig, LiveUsbPolicy, PersistConfig, StoragePolicy, VaultBinding,
};
use std::path::PathBuf;
use std::time::Duration;

pub(crate) fn print_usage() {
    println!(
        "\
mzd-persist {} — Crash-Safe Removable SD/USB & Guest Persistence (Zero SPI-NOR Writes)

USAGE:
  mzd-persist status   [OPTIONS]
  mzd-persist restore  [OPTIONS]
  mzd-persist sync     [OPTIONS]
  mzd-persist quiesce  [OPTIONS] [--budget-ms <MS>]
  mzd-persist wifi-psk [OPTIONS] [--out <FILE>]
  mzd-persist settings show|reset [OPTIONS]
  mzd-persist usb-lock [--lock-file <FILE>] [--timeout-ms <MS>] -- <CMD> [ARGS...]

OPTIONS:
  --data-dir <DIR>       Explicit data directory (validated removable unless --explicit-dir)
  --explicit-dir         Allow non-removable/desktop directory (for dev/sim/tests)
  --bluez-dir <DIR>      Live BlueZ runtime dir (default: {DEFAULT_BLUEZ_RUNTIME_DIR})
  --carplay-dir <DIR>    Live CarPlay/HomeKit key dir (default: {DEFAULT_CARPLAY_RUNTIME_DIR})
  --guest-id <ID>        Persist/restore guest app state at <guest-root>/<ID>/ (repeatable)
  --guest-root <DIR>     Guest state root dir (default: {DEFAULT_GUEST_RUNTIME_ROOT})
  --budget-ms <MS>       ACC-OFF quiesce flush budget in ms (default: 250; power cut at 410 ms)
  --out <FILE>           (wifi-psk) Atomically write 0600 passphrase file instead of stdout
  --live-usb <DEV>       On-demand FAT32 Live-USB block device (e.g. /dev/sda1; strict USB guard)
  --live-usb-dir <DIR>   Explicit mock Live-USB root directory (tests/offline inspection only)
  --live-usb-mount <DIR> Transient Live-USB mountpoint (default: {DEFAULT_LIVE_USB_MOUNT})
  --usb-lock-file <FILE> Shared FAT32 flock file (default: {DEFAULT_USB_FAT32_LOCK_FILE})
  --shader-dir <DIR>     Mesa shader cache dir (default: {DEFAULT_MESA_SHADER_CACHE_DIR})
  --wifi-psk-out <FILE>  (restore) Write restored 0600 Wi-Fi PSK to FILE
  --timezone-out <FILE>  (restore) Write restored POSIX timezone to FILE
  --last-bt-mac-out <F>  (live-usb restore) Write restored last-paired BT MAC to FILE
  --build-id <STR>       Mesa build ID for GLM1 cache validation (default: {DEFAULT_MESA_BUILD_ID})

ENVIRONMENT:
  MZD_DATA_DIR           Default for --data-dir if set",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) struct CommonOpts {
    pub(crate) cfg: PersistConfig,
    pub(crate) budget: Duration,
    pub(crate) out_file: Option<PathBuf>,
    pub(crate) live_usb_target: Option<(PathBuf, LiveUsbPolicy)>,
    pub(crate) live_usb_mount: PathBuf,
    pub(crate) usb_lock_file: PathBuf,
    pub(crate) shader_dir: Option<PathBuf>,
    pub(crate) wifi_psk_out: Option<PathBuf>,
    pub(crate) timezone_out: Option<PathBuf>,
    pub(crate) last_bt_mac_out: Option<PathBuf>,
    pub(crate) mesa_build_id: String,
    pub(crate) bluez_dir: PathBuf,
    pub(crate) carplay_dir: PathBuf,
    pub(crate) guest_vaults: Vec<VaultBinding>,
}

struct CommonFlagBuilder {
    data_dir: Option<PathBuf>,
    explicit_dir: bool,
    bluez_dir: PathBuf,
    carplay_dir: PathBuf,
    guest_root: PathBuf,
    guest_ids: Vec<String>,
    budget: Duration,
    out_file: Option<PathBuf>,
    live_usb_target: Option<(PathBuf, LiveUsbPolicy)>,
    live_usb_mount: PathBuf,
    usb_lock_file: PathBuf,
    shader_dir: Option<PathBuf>,
    wifi_psk_out: Option<PathBuf>,
    timezone_out: Option<PathBuf>,
    last_bt_mac_out: Option<PathBuf>,
    mesa_build_id: String,
}

impl CommonFlagBuilder {
    fn from_env() -> Self {
        let data_dir = std::env::var("MZD_DATA_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self {
            data_dir,
            explicit_dir: false,
            bluez_dir: PathBuf::from(DEFAULT_BLUEZ_RUNTIME_DIR),
            carplay_dir: PathBuf::from(DEFAULT_CARPLAY_RUNTIME_DIR),
            guest_root: PathBuf::from(DEFAULT_GUEST_RUNTIME_ROOT),
            guest_ids: Vec::new(),
            budget: DEFAULT_ACC_OFF_QUIESCE_BUDGET,
            out_file: None,
            live_usb_target: None,
            live_usb_mount: PathBuf::from(DEFAULT_LIVE_USB_MOUNT),
            usb_lock_file: PathBuf::from(DEFAULT_USB_FAT32_LOCK_FILE),
            shader_dir: None,
            wifi_psk_out: None,
            timezone_out: None,
            last_bt_mac_out: None,
            mesa_build_id: DEFAULT_MESA_BUILD_ID.to_string(),
        }
    }

    fn apply_flag(
        &mut self,
        args: &[String],
        idx: &mut usize,
        allow_budget: bool,
        allow_out: bool,
    ) -> Result<(), String> {
        match args[*idx].as_str() {
            "--data-dir" => self.data_dir = Some(PathBuf::from(next_val(args, idx, "--data-dir")?)),
            "--explicit-dir" => self.explicit_dir = true,
            "--bluez-dir" => self.bluez_dir = PathBuf::from(next_val(args, idx, "--bluez-dir")?),
            "--carplay-dir" => {
                self.carplay_dir = PathBuf::from(next_val(args, idx, "--carplay-dir")?)
            }
            "--guest-id" => self.guest_ids.push(next_val(args, idx, "--guest-id")?),
            "--guest-root" => self.guest_root = PathBuf::from(next_val(args, idx, "--guest-root")?),
            "--boot1" | "--boot1-image" => {
                return Err(format!(
                    "{} was retired with GLC1/boot1 persistence (installed cars use mmcblk0p4 ext4)",
                    args[*idx]
                ));
            }
            "--live-usb" => {
                let dev = PathBuf::from(next_val(args, idx, "--live-usb")?);
                self.live_usb_target = Some((dev, LiveUsbPolicy::HardwareLiveUsbOnly));
            }
            "--live-usb-dir" => {
                let dir = PathBuf::from(next_val(args, idx, "--live-usb-dir")?);
                self.live_usb_target = Some((dir, LiveUsbPolicy::ExplicitRootDir));
            }
            "--live-usb-mount" => {
                self.live_usb_mount = PathBuf::from(next_val(args, idx, "--live-usb-mount")?)
            }
            "--usb-lock-file" => {
                self.usb_lock_file = PathBuf::from(next_val(args, idx, "--usb-lock-file")?)
            }
            "--shader-dir" => {
                self.shader_dir = Some(PathBuf::from(next_val(args, idx, "--shader-dir")?))
            }
            "--wifi-psk-out" => {
                self.wifi_psk_out = Some(PathBuf::from(next_val(args, idx, "--wifi-psk-out")?))
            }
            "--timezone-out" => {
                self.timezone_out = Some(PathBuf::from(next_val(args, idx, "--timezone-out")?))
            }
            "--last-bt-mac-out" => {
                self.last_bt_mac_out =
                    Some(PathBuf::from(next_val(args, idx, "--last-bt-mac-out")?))
            }
            "--build-id" => self.mesa_build_id = next_val(args, idx, "--build-id")?,
            "--budget-ms" if allow_budget => {
                let raw = next_val(args, idx, "--budget-ms")?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --budget-ms `{raw}`"))?;
                self.budget = Duration::from_millis(ms);
            }
            "--out" if allow_out => {
                self.out_file = Some(PathBuf::from(next_val(args, idx, "--out")?))
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        Ok(())
    }

    fn build(self, access_mode: AccessMode) -> Result<CommonOpts, String> {
        let policy = if self.explicit_dir {
            StoragePolicy::ExplicitDirectory
        } else {
            StoragePolicy::RemovableOnly
        };

        let mut guest_vaults = Vec::with_capacity(self.guest_ids.len());
        for gid in &self.guest_ids {
            let binding = VaultBinding::guest(gid, &self.guest_root)
                .map_err(|e| format!("invalid --guest-id `{gid}`: {e}"))?;
            guest_vaults.push(binding);
        }
        let mut vaults = vec![
            VaultBinding::bluez(self.bluez_dir.clone()),
            VaultBinding::carplay_homekit(self.carplay_dir.clone()),
        ];
        vaults.extend(guest_vaults.iter().cloned());

        let cfg = PersistConfig {
            discovery: DiscoveryConfig {
                policy,
                access_mode,
                explicit_dir: self.data_dir,
                ..DiscoveryConfig::default()
            },
            vaults,
        };

        Ok(CommonOpts {
            cfg,
            budget: self.budget,
            out_file: self.out_file,
            live_usb_target: self.live_usb_target,
            live_usb_mount: self.live_usb_mount,
            usb_lock_file: self.usb_lock_file,
            shader_dir: self.shader_dir,
            wifi_psk_out: self.wifi_psk_out,
            timezone_out: self.timezone_out,
            last_bt_mac_out: self.last_bt_mac_out,
            mesa_build_id: self.mesa_build_id,
            bluez_dir: self.bluez_dir,
            carplay_dir: self.carplay_dir,
            guest_vaults,
        })
    }
}

pub(crate) fn parse_common(
    args: &[String],
    allow_budget: bool,
    allow_out: bool,
    access_mode: AccessMode,
) -> Result<CommonOpts, String> {
    let mut builder = CommonFlagBuilder::from_env();
    let mut i = 0;
    while i < args.len() {
        builder.apply_flag(args, &mut i, allow_budget, allow_out)?;
        i += 1;
    }
    builder.build(access_mode)
}

pub(crate) fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}
