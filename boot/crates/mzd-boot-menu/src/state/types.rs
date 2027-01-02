// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain enums, screen descriptors, USB bundle metadata, and input/action types for `mzd-boot`.

#![forbid(unsafe_code)]

use super::identity::{split_os_name_version, strip_trailing_version, DEFAULT_USB_NAME};
use std::path::PathBuf;
use std::time::Duration;

/// Bounded monotonic cooldown after dynamic USB menu insertion, update, or removal during which
/// Commander Push (`MenuInput::OkPress`) is ignored to prevent accidental confirmation of a
/// newly mutated menu while scroll navigation stays responsive.
pub const USB_MUTATION_PRESS_INHIBIT: Duration = Duration::from_millis(400);

/// Stable logical identity of each selectable row on the top-level boot menu (`Main` and
/// `MainWithUsb`). Focus preservation and action dispatch key off this identity rather than raw
/// row indices so dynamic USB discovery or removal can never shift selection onto another action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainMenuItem {
    BootInstalled,
    BootStock,
    RestoreFactory,
    TryUsb,
    InstallUsb,
}

/// Whether USB OS installation is permitted alongside Live-USB Try mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPolicy {
    /// Only Live-USB `Try` is shown; `Install` is hidden.
    TryOnly,
    /// Both Live-USB `Try` and internal `Install` are permitted.
    AllowInstall,
}

impl InstallPolicy {
    pub const fn from_allowed(allowed: bool) -> Self {
        if allowed {
            Self::AllowInstall
        } else {
            Self::TryOnly
        }
    }

    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::AllowInstall)
    }
}

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00a9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOsChoice {
    Custom,
    Stock,
}

/// Writable removable scratch medium (`>= 3 GiB` free) detected for Option 2A Uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchMedia {
    UsbDrive,
    SdCard,
}

impl ScratchMedia {
    pub const fn ready_text(self) -> &'static str {
        match self {
            Self::UsbDrive => "USB drive ready for temporary backup.",
            Self::SdCard => "SD card ready for temporary backup.",
        }
    }
}

/// Specific reason an inserted removable SD card cannot serve as temporary backup storage
/// during Option 2A Restore Factory (shown in amber instead of the generic USB prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchIssue {
    /// SD card formatted with exFAT (Stock 3.0.35 lacks an exFAT kernel driver).
    ExfatSd,
    /// SD card formatted with NTFS (Stock 3.0.35 lacks an NTFS kernel driver).
    NtfsSd,
    /// SD card sector 0 is all zeros (unformatted / wiped media).
    UnformattedSd,
    /// Writable FAT32/ext4 SD card with less than 3 GiB free.
    InsufficientSpaceSd,
    /// Hardware write-protected (`/sys/block/sdX/ro == 1`) or write-locked SD card.
    ReadOnlySd,
}

impl ScratchIssue {
    pub const fn guidance_text(self) -> &'static str {
        match self {
            Self::ExfatSd => "SD card is exFAT. Use FAT32 SD or USB (3 GB free).",
            Self::NtfsSd => "SD card is NTFS. Use FAT32 SD or USB (3 GB free).",
            Self::UnformattedSd => "SD card is unformatted. Format as FAT32 (3 GB free).",
            Self::InsufficientSpaceSd => "SD card needs 3 GB free for temporary backup.",
            Self::ReadOnlySd => "SD card is read-only. Use another SD or USB drive.",
        }
    }
}

/// Completion screen kind shown after a successful Install, Update, or Restore Factory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteKind {
    Install,
    Update,
    Restore,
}

impl CompleteKind {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Install => "Install Complete",
            Self::Update => "Update Complete",
            Self::Restore => "Restore Complete",
        }
    }

    /// True iff this completion screen MUST hard-gate restart on physical USB/SD removal.
    ///
    /// Restore Factory boots back into Stock Mazda Connect where leaving an installer USB
    /// plugged in would re-trigger `jci-autoupdate`. Install and Update boot directly into
    /// the installed custom OS (`MZB1_ACTION_INSTALL_COMPLETE`), where `mzdd` suppresses
    /// identical-bundle USB prompts, so a calm auto-restart without forcing unplug is safe.
    pub const fn requires_media_removal(self) -> bool {
        matches!(self, Self::Restore)
    }

    /// Single-line status copy rendered under the completion title (strictly ASCII `0x20..=0x7e`).
    pub fn prompt_text(self, media_removed: bool, auto_restart_s: Option<u8>) -> String {
        if self.requires_media_removal() {
            if media_removed {
                "Drive removed.".to_string()
            } else {
                "Unplug USB/SD drive to restart.".to_string()
            }
        } else if let Some(secs) = auto_restart_s {
            let s = secs.max(1);
            format!("Restarting in {s}s...")
        } else {
            "Press OK to restart.".to_string()
        }
    }
}

/// Calm, driver-safe error screen categories with structured diagnostic code + bounded detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorScreenKind {
    InstallFailedPreWrite { code: &'static str, detail: String },
    UpdateFailedPreWrite { code: &'static str, detail: String },
    RestoreFailedPreWrite { code: &'static str, detail: String },
    RecoverySafeToResume { code: &'static str, detail: String },
    LowBatteryPreWrite { code: &'static str, detail: String },
    UnsupportedStorage { code: &'static str },
}

impl ErrorScreenKind {
    pub fn title(&self) -> &'static str {
        match self {
            Self::InstallFailedPreWrite { .. } => "Install Failed",
            Self::UpdateFailedPreWrite { .. } => "Update Failed",
            Self::RestoreFailedPreWrite { .. } => "Restore Failed",
            Self::RecoverySafeToResume { .. } => "Operation Interrupted",
            Self::LowBatteryPreWrite { .. } => "Battery Too Low",
            Self::UnsupportedStorage { .. } => "Unsupported System",
        }
    }

    pub fn body(&self) -> &'static str {
        match self {
            Self::InstallFailedPreWrite { .. }
            | Self::UpdateFailedPreWrite { .. }
            | Self::RestoreFailedPreWrite { .. } => {
                "Your car was not modified. Check the drive and try again."
            }
            Self::RecoverySafeToResume { .. } => {
                "Your backup is safe on the USB/SD drive. Leave the drive plugged in and restart to resume automatically."
            }
            Self::LowBatteryPreWrite { .. } => {
                "Car battery is below 11.0 V. Start the engine and try again. No changes were made."
            }
            Self::UnsupportedStorage { .. } => {
                "This Mazda CMU layout isn't supported yet. No changes were made."
            }
        }
    }

    /// Concise diagnostic error code shown in muted text below the calm error body.
    pub fn diagnostic_code(&self) -> Option<&'static str> {
        let code = match self {
            Self::InstallFailedPreWrite { code, .. }
            | Self::UpdateFailedPreWrite { code, .. }
            | Self::RestoreFailedPreWrite { code, .. }
            | Self::RecoverySafeToResume { code, .. }
            | Self::LowBatteryPreWrite { code, .. }
            | Self::UnsupportedStorage { code } => *code,
        };
        (!code.is_empty()).then_some(code)
    }

    /// Optional concise single-line diagnostic detail rendered below `Code: <CODE>`.
    pub fn diagnostic_detail(&self) -> Option<&str> {
        let raw = match self {
            Self::InstallFailedPreWrite { detail, .. }
            | Self::UpdateFailedPreWrite { detail, .. }
            | Self::RestoreFailedPreWrite { detail, .. }
            | Self::RecoverySafeToResume { detail, .. }
            | Self::LowBatteryPreWrite { detail, .. } => detail.as_str(),
            Self::UnsupportedStorage { .. } => "",
        };
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Primary button label for this error screen.
    pub fn button_label(&self, can_return_to_menu: bool) -> &'static str {
        match self {
            Self::UnsupportedStorage { .. } => "Exit",
            _ if can_return_to_menu => "Back to Menu",
            _ => "Restart",
        }
    }
}

/// Verified bootloader (`boot/loader.bin` + `boot/recovery.cpio.*` + optional
/// `boot/early-init.cpio.*`) payloads bundled inside an `.mzd` OS bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoStageBundleInfo {
    pub stage1_bin_sha256: String,
    pub stage1_version: String,
    pub stage2_overlay_sha256: String,
    pub slot_initramfs_sha256: Option<String>,
}

/// Verified `.mzd` OS bundle currently plugged in.
///
/// Intentionally stores ONLY `bundle_path: PathBuf` (never an open `File` / `ZipArchive`)
/// so single-stick RO -> RW unmount never hits `-EBUSY`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub bundle_path: PathBuf,
    /// Optional stable slug identifier from `manifest.toml` (`id = "greenlight"`).
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub kernel_sha256: String,
    pub dtb_sha256: String,
    pub initramfs_sha256: Option<String>,
    /// Optional verified bootloader (`boot/loader.bin` + `boot/recovery.cpio.*`) metadata.
    pub two_stage: Option<TwoStageBundleInfo>,
    pub cmdline: Option<String>,
    /// Deterministic SHA-256 of the bundled bootloader (`boot/loader.bin`).
    pub bundled_mzd_boot_sha256: Option<String>,
    /// Optional short ASCII version of the bundled bootloader (e.g. `"1.0.0"`).
    pub bundled_mzd_boot_version: Option<String>,
    /// Optional OS-sourced first-time install tips from inline `manifest.toml` `install_tips`.
    /// Displayed strictly on full multi-minute first-time installs, never on fast upgrades or
    /// Restore Factory.
    pub install_tips: Vec<String>,
    /// Upfront rootfs extractability error (`None` when the bundle carries an extractable
    /// `.cpio.zst` or SVR4 `newc` `.cpio` initramfs; `Some(reason)` when incompatible for
    /// internal eMMC install/update).
    pub rootfs_install_error: Option<String>,
}

impl UsbBundleInfo {
    /// Return `(base_name, optional_version)` cleanly without duplicating trailing version strings.
    pub fn name_and_version(&self) -> (&str, Option<&str>) {
        if let Some(ver) = self
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let base = strip_trailing_version(&self.name, ver);
            let base = if base.is_empty() {
                DEFAULT_USB_NAME
            } else {
                base
            };
            (base, Some(ver))
        } else {
            let (base, ver) = split_os_name_version(&self.name);
            if base.is_empty() {
                (DEFAULT_USB_NAME, None)
            } else {
                (base, ver)
            }
        }
    }

    /// Return the effective OS rootfs identity SHA-256 (`os/initramfs.cpio.*`) for same-OS
    /// non-release upgrade transition detection.
    pub fn effective_rootfs_sha256(&self) -> Option<&str> {
        self.initramfs_sha256.as_deref()
    }
}

/// Whether [`Screen::UsbPicker`] is choosing an `.mzd` OS bundle to Try Once or Install/Upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbPickerIntent {
    Try,
    Install,
}

/// Requested initial screen when launching standalone `mzd-boot menu`
/// (`--initial-screen <menu|confirm-install|confirm-restore>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitialScreen {
    #[default]
    Menu,
    ConfirmInstall,
    ConfirmRestore,
}

impl InitialScreen {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Menu => "menu",
            Self::ConfirmInstall => "confirm-install",
            Self::ConfirmRestore => "confirm-restore",
        }
    }
}

/// Which top-level screen a confirmation modal returns to on `Cancel` / `Back`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnScreen {
    Main,
    Recovery,
    MainWithUsb,
    ParkedPopup,
    /// Return to `Screen::UsbPicker` (install flow) after cancelling `ConfirmInstall`.
    UsbPicker {
        from_caller: bool,
    },
    /// Direct entry via `--initial-screen confirm-install|confirm-restore`:
    /// `Cancel` / `Back` exits directly back to the caller's OS (`BootInstalled`
    /// when a custom OS is installed, or `BootStock` on first-time install from Stock).
    ExitToCaller,
}

/// Active calm monochrome progress screen (`Screen 8` / `Screen 9` / `Screen 10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    /// First-time Path A install (multi-minute `p1` shrink/restore with USB/SD).
    FirstTimeInstall,
    /// Fast thrash-free Path A OS swap to a different OS (`~5–15 s`, zero `p1` touch).
    Installing,
    /// Fast thrash-free Path A in-place upgrade of the same OS (`~5–15 s`, zero `p1` touch).
    Upgrading,
    /// Option 2A full Uninstall (multi-minute `p1` restore with USB/SD).
    Uninstalling,
}

/// Progress step index (`0 = Verifying 25%`, `1 = active work`, `2 = Restarting 100%`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressStep {
    pub pct: u8,
    pub label: &'static str,
    pub eta_secs: Option<u16>,
    pub done: bool,
}

pub const FIRST_INSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Restoring Mazda resources",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const INSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Installing",
        eta_secs: Some(15),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const UPGRADE_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Upgrading",
        eta_secs: Some(15),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const UNINSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Restoring Mazda resources",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

/// Current visible `mzd-boot` screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// Screen 1: Hold Back at startup (`Boot <Name>`, `Boot Mazda Connect`, `Uninstall <Name>`).
    Main { focus: usize },
    /// Screen 2: 3× failed boots (`Boot Mazda Connect`, `Retry <Name>`, `Uninstall <Name>`).
    Recovery {
        focus: usize,
        countdown_s: u8,
        paused: bool,
    },
    /// Screen 3: Main menu with live USB OS stick plugged in (keeps `Restore Factory` visible).
    MainWithUsb { focus: usize },
    /// OS bundle picker shown when a USB drive carries 2..=8 verified `*.mzd` files.
    UsbPicker {
        focus: usize,
        intent: UsbPickerIntent,
        return_to: ReturnScreen,
    },
    /// Screen 4: Confirm Uninstall (`Cancel` focused by default -> `Restore Factory`, gated by 3 GB USB/SD).
    ConfirmUninstall {
        focus: usize,
        return_to: ReturnScreen,
    },
    /// Screen 5: Confirm Install (`Cancel` focused by default -> `Install`).
    ConfirmInstall {
        focus: usize,
        return_to: ReturnScreen,
    },
    /// Screen 6: Hosted parked USB popup (`Cancel` focused by default, `Try`, optional `Install`).
    ParkedPopup { focus: usize },
    /// Screen 8 / 9 / 10: Calm monochrome progress (all inputs locked).
    Progress {
        kind: ProgressKind,
        step_idx: usize,
        pct_override: Option<u8>,
        eta_secs_override: Option<u16>,
    },
    /// Post-action completion screen: Restore Factory requires unplugging USB/SD before Restart;
    /// Install/Update show a calm auto-restart countdown (with immediate OK override).
    ActionComplete {
        kind: CompleteKind,
        media_removed: bool,
        auto_restart_s: Option<u8>,
    },
    /// Calm error screen explaining safety state and offering Back to Menu or Restart.
    Error {
        kind: ErrorScreenKind,
        can_return_to_menu: bool,
    },
}

/// Strictly Commander-knob-only input events (zero touch events exist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuInput {
    RotateCw,
    RotateCcw,
    Left,
    Right,
    OkPress,
    OkRelease,
    Back,
    /// Mazda physical `★` Favorites button (`VIP 0x00a9`, legacy `0x00b6`), toggles default OS on bootable rows.
    Favorite,
    Preempt,
    Tick1s,
    UsbInserted(Vec<UsbBundleInfo>),
    UsbRemoved,
    /// Live removable USB/SD (`>= 3 GiB` writable) scratch media change for Option 2A Uninstall.
    ScratchMediaChanged(Option<ScratchMedia>),
    /// Specific SD scratch issue (exFAT / NTFS / <3 GB / read-only) detected when no scratch media is ready.
    ScratchIssueChanged(Option<ScratchIssue>),
    /// Watched removable drive was physically unplugged while on `Screen::ActionComplete`.
    WatchedMediaRemoved,
}

/// Action requested by the state machine for the host runner to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    None,
    BootInstalled,
    BootStock,
    TryUsb(Box<UsbBundleInfo>),
    InstallUsb(Box<UsbBundleInfo>),
    UninstallStock,
    /// User toggled the power-on default OS via `★` Favorites; persist to `MZB1 v2` on `boot1` and stay in menu!
    PersistDefaultOs(DefaultOsChoice),
    /// Driver confirmed `[Restart]` on `Screen::ActionComplete` or `Screen::Error`.
    Restart,
    Dismiss,
    Preempted,
}

impl MenuAction {
    /// Concise, log-safe static label for structured `MZD_BOOT_MENU_ACTION` / Reverse-interlock
    /// telemetry (never dumps raw paths or multi-line debug state).
    pub const fn log_label(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BootInstalled => "boot-installed",
            Self::BootStock => "boot-stock",
            Self::TryUsb(_) => "try-usb",
            Self::InstallUsb(_) => "install-usb",
            Self::UninstallStock => "uninstall-stock",
            Self::PersistDefaultOs(_) => "persist-default",
            Self::Restart => "restart",
            Self::Dismiss => "dismiss",
            Self::Preempted => "preempted",
        }
    }
}
