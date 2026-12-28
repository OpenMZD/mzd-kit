// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Stock-`3.0.35` Stage 2 interactive `mzd-boot` menu runner (`#37` + `#38` Single-Slot `MZB1 v2`).
//!
//! Drives the complete interactive [`mzd_boot_menu::state::MenuState`] state machine directly on
//! Stock `3.0.35` `/dev/fb0` (`mzd_boot_menu::fbdev::Fb0Display` + `render`) in **ONE continuous
//! zero-flicker `/dev/fb0` session** (no DRM-to-fb0 handover, no Linux 7 hop!):
//! - `ConfirmInstall` -> `0%..100%` Path A Install -> `Install Complete`
//! - `MainMenu` (`Boot <OS>`, `Boot Mazda Connect`, `★` Default toggle via [`BootControlStore`],
//!   live USB single-slot atomic `Update <OS>`, `Try <OS>` via `oc_kexec_jump.ko`, `Restore Factory`
//!   restoring `/dev/ffx00` Sector 0 FIRST per INV-05 -> expanding `relfs` `p1` -> removing
//!   `p3`/`p4` -> `Restore Complete`)
//! - `Recovery` & calm `Error` screens!
//!
//! [`BootControlStore`] abstracts single-slot `MZB1 v2` (`mmcblk0boot1` sectors `1`/`5`) +
//! immutable `p4:/mzd-boot/os/meta.toml` metadata for both live Stock `3.0.35` execution and
//! deterministic offline tests.

mod boot_store;
mod carrier_args;
#[cfg(target_os = "linux")]
pub mod linux_stage2;
mod session;
mod storage_probe;

#[cfg(test)]
mod tests;

pub use boot_store::{BootControlStore, Mzb1BootControlStore, Stage2BootSnapshot};
pub use carrier_args::{
    StockCmdlineSource, build_stage2_boot_installed_args, build_stage2_boot_stock_args,
    build_stage2_try_usb_args, build_stage2_wdog_reset_args, resolve_bundle_rootfs_source,
    sanitize_stock_cmdline_fallback, select_stage2_os_data_dev,
};
pub use session::{
    Stage2HardwareOps, build_initial_menu_state, resolve_os_update_progress, run_stage2_session,
    update_phase_label,
};
pub use storage_probe::{probe_boot1_state, probe_cmu_storage_from_paths};

use mzd_boot_layout::mzb1::{MZB1_RC_OS_LOAD_ERR, MZB1_RC_STRIKE_EXHAUSTED};
use mzd_boot_layout::os_meta::DefaultOs;
use mzd_boot_menu::state::{
    DEFAULT_RECOVERY_COUNTDOWN_S, DefaultOsChoice, InitialScreen, MenuAction,
};
use std::path::PathBuf;

/// Relative path of the one-shot Stage 2 boot intent file inside the OS data partition (`p4` or
/// legacy `p3`). Consumed and unlinked immediately before dispatch so power cuts never boot-loop.
pub const NEXT_ACTION_REL_PATH: &str = "mzd-boot/next-action";
pub(crate) const MAX_NEXT_ACTION_BYTES: u64 = 64;

/// Initial screen selector for Pure-Stock-`3.0.35` Stage 2 `mzd-boot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage2InitialScreen {
    #[default]
    Menu,
    ConfirmInstall,
    ConfirmRestore,
    Recovery,
}

impl Stage2InitialScreen {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            "recovery" => Some(Self::Recovery),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Menu => "menu",
            Self::ConfirmInstall => "confirm-install",
            Self::ConfirmRestore => "confirm-restore",
            Self::Recovery => "recovery",
        }
    }

    pub const fn to_menu_initial_screen(self) -> InitialScreen {
        match self {
            Self::Menu | Self::Recovery => InitialScreen::Menu,
            Self::ConfirmInstall => InitialScreen::ConfirmInstall,
            Self::ConfirmRestore => InitialScreen::ConfirmRestore,
        }
    }
}

/// One-shot boot intent persisted by a running OS before rebooting into Stage 2 `mzd-boot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage2BootIntent {
    BootStock,
    Menu,
    ConfirmInstall,
    ConfirmRestore,
}

impl Stage2BootIntent {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "boot-stock" => Some(Self::BootStock),
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            _ => None,
        }
    }
}

/// Convert between `mzd-boot-layout`'s [`DefaultOs`] and `mzd-boot-menu`'s [`DefaultOsChoice`].
pub const fn default_os_to_choice(d: DefaultOs) -> DefaultOsChoice {
    match d {
        DefaultOs::Custom => DefaultOsChoice::Custom,
        DefaultOs::Stock => DefaultOsChoice::Stock,
    }
}

/// Convert between `mzd-boot-menu`'s [`DefaultOsChoice`] and `mzd-boot-layout`'s [`DefaultOs`].
pub const fn choice_to_default_os(c: DefaultOsChoice) -> DefaultOs {
    match c {
        DefaultOsChoice::Custom => DefaultOs::Custom,
        DefaultOsChoice::Stock => DefaultOs::Stock,
    }
}

/// Parse exact `mzd_boot.stage1_rc=<N>` token from `/proc/cmdline`.
pub fn parse_stage1_cmdline_rc(cmdline: &str) -> Option<u32> {
    cmdline
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("mzd_boot.stage1_rc="))
        .and_then(|val| val.parse::<u32>().ok())
}

/// Return `true` when Stage 1 passed `mzd_boot.stage1_rc=2` (`MZB1_RC_STRIKE_EXHAUSTED`) or
/// `mzd_boot.stage1_rc=3` (`MZB1_RC_OS_LOAD_ERR`).
pub fn cmdline_indicates_stage1_recovery(cmdline: &str) -> bool {
    matches!(
        parse_stage1_cmdline_rc(cmdline),
        Some(MZB1_RC_STRIKE_EXHAUSTED | MZB1_RC_OS_LOAD_ERR)
    )
}

/// Configuration for a Pure-Stock-`3.0.35` Stage 2 interactive menu session.
#[derive(Debug, Clone)]
pub struct Stage2SessionConfig {
    pub version: String,
    pub initial_screen: Stage2InitialScreen,
    pub bench_stdin: bool,
    pub usb_settle_ms: u64,
    pub allow_install: bool,
    pub allow_uninstall: bool,
    pub cancel_exits_to_stock: bool,
    pub stock_toob_fallback_dst: Option<PathBuf>,
    pub recovery_countdown_s: u8,
}

impl Default for Stage2SessionConfig {
    fn default() -> Self {
        Self {
            version: concat!("v", env!("CARGO_PKG_VERSION")).to_string(),
            initial_screen: Stage2InitialScreen::Menu,
            bench_stdin: false,
            usb_settle_ms: mzd_boot_menu::hw_linux::DEFAULT_USB_SETTLE_MS,
            allow_install: true,
            allow_uninstall: true,
            cancel_exits_to_stock: false,
            stock_toob_fallback_dst: Some(PathBuf::from("/run/mzd-boot/ffx00-stock.bin")),
            recovery_countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
        }
    }
}

/// Output of one interactive menu step returned to the Stage 2 orchestrator.
#[derive(Debug, Clone)]
pub struct Stage2MenuRunResult {
    pub action: MenuAction,
    pub usb_dev: Option<PathBuf>,
    pub scratch_dev: Option<PathBuf>,
    pub recovered_stock_toob: Option<PathBuf>,
    /// Most recent calibrated Renesas VIP ATOD battery voltage reading in millivolts (`None` if
    /// no ATOD response has been observed yet).
    pub last_battery_mv: Option<u16>,
}

/// Validate the latest calibrated Renesas VIP ATOD battery voltage against the single-source
/// [`mzd_boot_layout::MIN_SAFE_BATTERY_MV`] (`11,000 mV`) safety floor before any mutating
/// internal flash write.
///
/// Returns `Ok(())` when `battery_mv` is `>= 11,000 mV` or `None` (no ATOD sample yet); returns
/// `Err(mv)` when a calibrated reading is strictly below `11,000 mV`.
pub const fn check_stage2_battery_mv(battery_mv: Option<u16>) -> Result<(), u16> {
    match battery_mv {
        Some(mv) if mv < mzd_boot_layout::MIN_SAFE_BATTERY_MV => Err(mv),
        _ => Ok(()),
    }
}

/// Result of executing a mutating Stage 2 operation (First-Time Install, Single-Slot Update, Restore Factory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2ActionOutcome {
    Succeeded {
        watched_dev: Option<PathBuf>,
    },
    Failed {
        err: String,
        recovery_in_progress: bool,
    },
}

/// Terminal exit reason of [`run_stage2_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2ExitReason {
    BootedInstalled,
    BootedStock,
    TriedUsb { os_name: String },
    RestartRequested,
    UnsupportedStorageRefused { code: &'static str },
    Preempted,
    Dismissed,
}
