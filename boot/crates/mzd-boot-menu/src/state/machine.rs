// SPDX-License-Identifier: GPL-3.0-or-later
//! Core `MenuState` data model, constructors, and read-only identity/layout queries.

#![forbid(unsafe_code)]

use super::identity::{
    compute_upgrade_sha_transition, is_same_os_identity, normalize_mzd_boot_version,
    sanitize_os_label, sanitize_os_version, split_os_name_version, strip_trailing_version,
    DEFAULT_COMPLETE_AUTO_RESTART_S, DEFAULT_INSTALLED_NAME, DEFAULT_USB_NAME,
};
use super::types::{
    CompleteKind, DefaultOsChoice, ErrorScreenKind, InstallPolicy, ScratchIssue, ScratchMedia,
    Screen, UsbBundleInfo,
};

/// Complete `mzd-boot` UI state.
#[derive(Debug, Clone)]
pub struct MenuState {
    pub version: String,
    /// Optional stable OS slug identifier (`p4:/mzd-boot/os/meta.toml` `id = "greenlight"`).
    pub installed_id: Option<String>,
    pub installed_name: String,
    pub installed_version: Option<String>,
    /// Recorded SHA-256 of the currently installed OS's `rootfs.tar` (`meta.toml`).
    pub installed_rootfs_sha256: Option<String>,
    /// Recorded SHA-256 (Stage 1 `MZD1`) of currently installed `/dev/ffx00` `mzd-boot`
    /// (`None` on first-time install).
    pub installed_mzd_boot_sha256: Option<String>,
    /// True when no custom OS is installed yet (first-time install shows `<Name> <Ver>` +
    /// `Exit`/`Cancel` / `Install`, writing Stage 1, Stage 2 `p3`, and OS data `p4`).
    pub is_first_time_install: bool,
    /// True when a direct-entry confirm screen (`ReturnScreen::ExitToCaller`) was launched from
    /// Stock Mazda Connect (`mzd_boot.confirm_install=1`) so `Exit`/`Back` returns straight to
    /// Stock Mazda Connect even when Two-Stage `p3`/`p4` is already installed.
    pub cancel_exits_to_stock: bool,
    pub default_os: DefaultOsChoice,
    /// Require a writable `>= 3 GiB` USB/SD scratch drive on `ConfirmUninstall`.
    pub require_scratch_for_uninstall: bool,
    pub scratch_media: Option<ScratchMedia>,
    /// Specific amber guidance when an inserted SD card is unsuitable (exFAT / NTFS / <3 GB / RO).
    pub scratch_issue: Option<ScratchIssue>,
    /// Transient inline amber notice shown on Main/MainWithUsb (e.g. `"Could not save default."`).
    pub status_notice: Option<String>,
    pub install_policy: InstallPolicy,
    pub allow_uninstall: bool,
    pub usb: Option<UsbBundleInfo>,
    pub screen: Screen,
}

impl MenuState {
    pub fn new_main(
        version: impl Into<String>,
        installed_name: Option<&str>,
        usb: Option<UsbBundleInfo>,
        allow_install: bool,
        allow_uninstall: bool,
    ) -> Self {
        let screen = if usb.is_some() {
            Screen::MainWithUsb { focus: 0 }
        } else {
            Screen::Main { focus: 0 }
        };
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            install_policy: InstallPolicy::from_allowed(allow_install),
            allow_uninstall,
            usb,
            screen,
        }
    }

    pub fn new_recovery(
        version: impl Into<String>,
        installed_name: Option<&str>,
        countdown_s: u8,
        allow_install: bool,
        allow_uninstall: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            install_policy: InstallPolicy::from_allowed(allow_install),
            allow_uninstall,
            usb: None,
            screen: Screen::Recovery {
                focus: 0,
                countdown_s: countdown_s.max(1),
                paused: false,
            },
        }
    }

    pub fn new_parked_popup(
        version: impl Into<String>,
        installed_name: Option<&str>,
        usb: UsbBundleInfo,
        allow_install: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            install_policy: InstallPolicy::from_allowed(allow_install),
            allow_uninstall: false,
            usb: Some(usb),
            screen: Screen::ParkedPopup { focus: 0 },
        }
    }

    pub fn new_complete(
        version: impl Into<String>,
        kind: CompleteKind,
        media_removed: bool,
    ) -> Self {
        let auto_restart_s = if kind.requires_media_removal() {
            None
        } else {
            Some(DEFAULT_COMPLETE_AUTO_RESTART_S)
        };
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: DEFAULT_INSTALLED_NAME.to_string(),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            install_policy: InstallPolicy::TryOnly,
            allow_uninstall: false,
            usb: None,
            screen: Screen::ActionComplete {
                kind,
                media_removed,
                auto_restart_s,
            },
        }
    }

    pub fn new_error(
        version: impl Into<String>,
        kind: ErrorScreenKind,
        can_return_to_menu: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: DEFAULT_INSTALLED_NAME.to_string(),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            install_policy: InstallPolicy::TryOnly,
            allow_uninstall: false,
            usb: None,
            screen: Screen::Error {
                kind,
                can_return_to_menu,
            },
        }
    }

    /// True iff USB installation is enabled alongside Live-USB Try mode.
    pub const fn install_allowed(&self) -> bool {
        self.install_policy.is_allowed()
    }

    /// Update whether USB installation is permitted.
    pub fn set_allow_install(&mut self, allowed: bool) {
        self.install_policy = InstallPolicy::from_allowed(allowed);
    }

    /// Return `(base_name, optional_version)` for the currently installed OS without double versions.
    pub fn installed_name_and_version(&self) -> (&str, Option<&str>) {
        if let Some(ver) = self
            .installed_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let base = strip_trailing_version(&self.installed_name, ver);
            let base = if base.is_empty() {
                DEFAULT_INSTALLED_NAME
            } else {
                base
            };
            (base, Some(ver))
        } else {
            let (base, ver) = split_os_name_version(&self.installed_name);
            if base.is_empty() {
                (DEFAULT_INSTALLED_NAME, None)
            } else {
                (base, ver)
            }
        }
    }

    /// Version-free base name for the installed OS (for `Uninstall <OS>`, `Retry <OS>`, etc.).
    pub fn installed_base_name(&self) -> &str {
        self.installed_name_and_version().0
    }

    /// Return `(base_name, optional_version)` for the active USB OS bundle.
    pub fn usb_name_and_version(&self) -> (&str, Option<&str>) {
        match self.usb.as_ref() {
            Some(u) => u.name_and_version(),
            None => (DEFAULT_USB_NAME, None),
        }
    }

    /// True iff this action is an in-place upgrade of the exact same installed OS (not a fresh
    /// first-time install and not an OS swap to a different OS).
    pub fn is_same_os_upgrade(&self) -> bool {
        if self.is_first_time_install {
            return false;
        }
        let Some(usb) = self.usb.as_ref() else {
            return false;
        };
        let (inst_base, _) = self.installed_name_and_version();
        let (usb_base, _) = usb.name_and_version();
        is_same_os_identity(
            self.installed_id.as_deref(),
            inst_base,
            usb.id.as_deref(),
            usb_base,
        )
    }

    /// Return `Some((old8, new8))` (lowercase 8-char SHA-256 prefixes) when upgrading the same OS
    /// between two builds that share the same version string (or both omit version) and carry
    /// distinct `rootfs_tar_sha256` hashes (e.g. non-release builds `fe329cde -> aab38211`).
    pub fn upgrade_sha_transition(&self) -> Option<(String, String)> {
        if !self.is_same_os_upgrade() {
            return None;
        }
        let usb = self.usb.as_ref()?;
        let (_, inst_ver) = self.installed_name_and_version();
        let (_, usb_ver) = usb.name_and_version();
        compute_upgrade_sha_transition(
            inst_ver,
            self.installed_rootfs_sha256.as_deref(),
            usb_ver,
            usb.rootfs_tar_sha256.as_deref(),
        )
    }

    /// True iff the plugged USB bundle includes a standalone `mzd-boot` payload whose SHA-256
    /// differs from the currently installed `mzd-boot` (displays the quiet informational
    /// `mzd-boot <cur> → <new>` line on `ConfirmInstall`).
    pub fn has_different_bundled_mzd_boot(&self) -> bool {
        if self.is_first_time_install {
            return false;
        }
        let Some(usb) = self.usb.as_ref() else {
            return false;
        };
        let Some(bundled) = usb
            .bundled_mzd_boot_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        match self
            .installed_mzd_boot_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(installed) => !installed.eq_ignore_ascii_case(bundled),
            None => true,
        }
    }

    /// Return `(current_ver, target_label)` for the quiet `mzd-boot` comparison row when
    /// `has_different_bundled_mzd_boot()` is true, or `None` when omitted/identical.
    pub fn mzd_boot_transition_labels(&self) -> Option<(String, String)> {
        if !self.has_different_bundled_mzd_boot() {
            return None;
        }
        let cur_norm = normalize_mzd_boot_version(&self.version);
        let cur = if cur_norm.is_empty() {
            "current".to_string()
        } else {
            cur_norm.to_string()
        };
        let usb_ver = self
            .usb
            .as_ref()
            .and_then(|u| u.bundled_mzd_boot_version.as_deref())
            .and_then(|v| sanitize_os_version(Some(v)));
        let next = match usb_ver {
            Some(v) => {
                let norm = normalize_mzd_boot_version(&v);
                if norm.is_empty() {
                    "bundled".to_string()
                } else if norm.eq_ignore_ascii_case(&cur) {
                    "different".to_string()
                } else {
                    norm.to_string()
                }
            }
            None => "bundled".to_string(),
        };
        Some((cur, next))
    }

    /// True iff the `Uninstall` confirmation action is unlocked (either legacy Zero-USB mode or
    /// Path A Option 2A with a verified `>= 3 GiB` writable USB/SD scratch drive ready).
    pub fn uninstall_ready(&self) -> bool {
        !self.require_scratch_for_uninstall || self.scratch_media.is_some()
    }

    pub fn usb_name(&self) -> &str {
        self.usb
            .as_ref()
            .map(|u| u.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_USB_NAME)
    }

    /// True iff the currently focused row supports the Mazda `★` Favorites default toggle
    /// (`Boot <Name>` or `Boot Mazda Connect` on `Main` / `MainWithUsb`), controlling whether
    /// the contextual footer displays `★ Default`.
    pub fn focus_supports_favorite_default(&self) -> bool {
        match self.screen {
            Screen::Main { focus } => focus == 0 || focus == 1,
            Screen::MainWithUsb { focus } => {
                let usb_rows = if self.install_allowed() { 2 } else { 1 };
                focus == usb_rows || focus == usb_rows + 1
            }
            _ => false,
        }
    }

    /// Number of selectable rows on the current screen.
    pub fn row_count(&self) -> usize {
        match self.screen {
            Screen::Main { .. } | Screen::Recovery { .. } => {
                if self.allow_uninstall {
                    3
                } else {
                    2
                }
            }
            Screen::MainWithUsb { .. } => {
                let usb_rows = if self.install_allowed() { 2 } else { 1 };
                let sys_rows = 2;
                let uninst_rows = usize::from(self.allow_uninstall);
                usb_rows + sys_rows + uninst_rows
            }
            Screen::ConfirmUninstall { .. } => {
                // Option 2A gate (Path A only): Uninstall row stays disabled until 3 GB writable USB/SD is ready.
                if self.uninstall_ready() {
                    2
                } else {
                    1
                }
            }
            Screen::ConfirmInstall { .. } => 2,
            Screen::ParkedPopup { .. } => {
                if self.install_allowed() {
                    3
                } else {
                    2
                }
            }
            Screen::Progress { .. } => 0,
            Screen::ActionComplete { .. } | Screen::Error { .. } => 1,
        }
    }
}
