// SPDX-License-Identifier: GPL-3.0-or-later
//! Commander input transitions, hotplug focus preservation, and FMVSS 111 Reverse interlock.

#![forbid(unsafe_code)]

use super::identity::DEFAULT_RECOVERY_COUNTDOWN_S;
use super::machine::MenuState;
use super::types::{
    DefaultOsChoice, ErrorScreenKind, InitialScreen, MenuAction, MenuInput, ProgressKind,
    ReturnScreen, ScratchMedia, Screen, UsbBundleInfo,
};

impl MenuState {
    /// Apply a requested `--initial-screen` after initial USB/scratch settle.
    /// Direct confirm screens (`ConfirmInstall` / `ConfirmRestore`) fall back cleanly to
    /// `Main` / `MainWithUsb` when their prerequisite (USB bundle / stock backup) is absent.
    pub fn apply_initial_screen(&mut self, initial: InitialScreen) {
        match initial {
            InitialScreen::Menu => {
                if matches!(self.screen, Screen::Main { .. }) && self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                }
            }
            InitialScreen::ConfirmInstall => {
                if self.usb.is_some() && self.install_allowed() {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                } else {
                    self.screen = Screen::Main { focus: 0 };
                }
            }
            InitialScreen::ConfirmRestore => {
                if self.allow_uninstall {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                } else {
                    self.screen = Screen::Main { focus: 0 };
                }
            }
        }
    }

    fn return_to_screen(&mut self, target: ReturnScreen) {
        self.screen = match target {
            ReturnScreen::Main | ReturnScreen::ExitToCaller | ReturnScreen::MainWithUsb => {
                if self.usb.is_some() {
                    Screen::MainWithUsb { focus: 0 }
                } else {
                    Screen::Main { focus: 0 }
                }
            }
            ReturnScreen::Recovery => Screen::Recovery {
                focus: 0,
                countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
                paused: true,
            },
            ReturnScreen::ParkedPopup => Screen::ParkedPopup { focus: 0 },
        };
    }

    fn cancel_or_return(&mut self, target: ReturnScreen) -> MenuAction {
        match target {
            ReturnScreen::ExitToCaller => {
                if self.is_first_time_install || self.cancel_exits_to_stock {
                    MenuAction::BootStock
                } else {
                    MenuAction::BootInstalled
                }
            }
            other => {
                self.return_to_screen(other);
                MenuAction::None
            }
        }
    }

    /// Apply one Commander/hotplug/timer event and return the resulting action (if any).
    pub fn handle_input(&mut self, input: MenuInput) -> MenuAction {
        // Progress screens lock ALL user inputs cleanly!
        if matches!(self.screen, Screen::Progress { .. }) {
            return MenuAction::None;
        }

        match input {
            MenuInput::Preempt => MenuAction::Preempted,
            MenuInput::OkRelease => MenuAction::None,
            MenuInput::ScratchMediaChanged(media) => self.handle_scratch_media_changed(media),
            MenuInput::ScratchIssueChanged(issue) => {
                self.scratch_issue = issue;
                MenuAction::None
            }
            MenuInput::WatchedMediaRemoved => {
                if let Screen::ActionComplete {
                    kind,
                    auto_restart_s,
                    ..
                } = self.screen
                {
                    self.screen = Screen::ActionComplete {
                        kind,
                        media_removed: true,
                        auto_restart_s,
                    };
                }
                MenuAction::None
            }
            MenuInput::Tick1s => self.handle_tick_1s(),
            MenuInput::UsbInserted(info) => self.handle_usb_inserted(*info),
            MenuInput::UsbRemoved => self.handle_usb_removed(),
            MenuInput::RotateCw | MenuInput::Right => {
                self.status_notice = None;
                self.rotate(1);
                MenuAction::None
            }
            MenuInput::RotateCcw | MenuInput::Left => {
                self.status_notice = None;
                self.rotate(-1);
                MenuAction::None
            }
            MenuInput::Favorite => {
                self.status_notice = None;
                self.handle_favorite()
            }
            MenuInput::Back => {
                self.status_notice = None;
                self.handle_back()
            }
            MenuInput::OkPress => {
                self.status_notice = None;
                self.handle_ok()
            }
        }
    }

    fn handle_scratch_media_changed(&mut self, media: Option<ScratchMedia>) -> MenuAction {
        self.scratch_media = media;
        if media.is_some() {
            self.scratch_issue = None;
        }
        if let Screen::ConfirmUninstall { focus, return_to } = self.screen {
            if !self.uninstall_ready() && focus > 0 {
                // Immediately clamp focus back to Cancel if scratch drive is unplugged!
                self.screen = Screen::ConfirmUninstall {
                    focus: 0,
                    return_to,
                };
            }
        }
        MenuAction::None
    }

    fn handle_tick_1s(&mut self) -> MenuAction {
        match self.screen {
            Screen::Recovery {
                focus,
                countdown_s,
                paused,
            } => {
                if !paused {
                    if countdown_s <= 1 {
                        return MenuAction::BootStock;
                    }
                    self.screen = Screen::Recovery {
                        focus,
                        countdown_s: countdown_s - 1,
                        paused: false,
                    };
                }
            }
            Screen::ActionComplete {
                kind,
                media_removed,
                auto_restart_s: Some(secs),
            } if !kind.requires_media_removal() || media_removed => {
                if secs <= 1 {
                    return MenuAction::Restart;
                }
                self.screen = Screen::ActionComplete {
                    kind,
                    media_removed,
                    auto_restart_s: Some(secs - 1),
                };
            }
            _ => {}
        }
        MenuAction::None
    }

    fn handle_usb_inserted(&mut self, info: UsbBundleInfo) -> MenuAction {
        self.usb = Some(info);
        // Intentionally only transition from `Main` -> `MainWithUsb`; `Recovery` keeps
        // its 12s auto-rescue countdown active so a forgotten USB stick cannot disarm
        // automatic crash-loop fallback to Mazda Connect.
        // If the driver already scrolled off row 0 on `Main` (e.g. to "Boot Mazda Connect"
        // or "Restore Factory") while async USB verification was running, shift `focus`
        // down by `usb_rows` so their highlighted row never jumps out from under them.
        if let Screen::Main { focus } = self.screen {
            let usb_rows = if self.install_allowed() { 2 } else { 1 };
            let shifted = if focus > 0 {
                focus.saturating_add(usb_rows)
            } else {
                0
            };
            self.screen = Screen::MainWithUsb { focus: 0 };
            let max_idx = self.row_count().saturating_sub(1);
            self.screen = Screen::MainWithUsb {
                focus: shifted.min(max_idx),
            };
        } else if let Screen::ConfirmInstall { focus, return_to } = self.screen {
            let max_idx = self.row_count().saturating_sub(1);
            if focus > max_idx {
                self.screen = Screen::ConfirmInstall {
                    focus: 0,
                    return_to,
                };
            }
        }
        MenuAction::None
    }

    fn handle_usb_removed(&mut self) -> MenuAction {
        self.usb = None;
        match self.screen {
            Screen::MainWithUsb { .. } => {
                self.screen = Screen::Main { focus: 0 };
                MenuAction::None
            }
            Screen::ConfirmInstall { return_to, .. } => {
                if return_to == ReturnScreen::ParkedPopup {
                    MenuAction::Preempted
                } else {
                    self.screen = Screen::Main { focus: 0 };
                    MenuAction::None
                }
            }
            Screen::ParkedPopup { .. } => MenuAction::Preempted,
            _ => MenuAction::None,
        }
    }

    fn handle_favorite(&mut self) -> MenuAction {
        let target = match self.screen {
            Screen::Main { focus: 0 } => Some(DefaultOsChoice::Custom),
            Screen::Main { focus: 1 } => Some(DefaultOsChoice::Stock),
            Screen::MainWithUsb { focus } => {
                let usb_rows = if self.install_allowed() { 2 } else { 1 };
                if focus == usb_rows {
                    Some(DefaultOsChoice::Custom)
                } else if focus == usb_rows + 1 {
                    Some(DefaultOsChoice::Stock)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(choice) = target {
            if self.default_os != choice {
                self.default_os = choice;
                return MenuAction::PersistDefaultOs(choice);
            }
        }
        MenuAction::None
    }

    fn rotate(&mut self, delta: isize) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        let step = |f: usize| -> usize {
            (f as isize)
                .saturating_add(delta)
                .clamp(0, (n - 1) as isize) as usize
        };
        self.screen = match self.screen {
            Screen::Main { focus } => Screen::Main { focus: step(focus) },
            Screen::Recovery {
                focus, countdown_s, ..
            } => Screen::Recovery {
                focus: step(focus),
                countdown_s,
                paused: true,
            },
            Screen::MainWithUsb { focus } => Screen::MainWithUsb { focus: step(focus) },
            Screen::ConfirmUninstall { focus, return_to } => Screen::ConfirmUninstall {
                focus: if self.uninstall_ready() {
                    step(focus)
                } else {
                    0
                },
                return_to,
            },
            Screen::ConfirmInstall { focus, return_to } => Screen::ConfirmInstall {
                focus: step(focus),
                return_to,
            },
            Screen::ParkedPopup { focus } => Screen::ParkedPopup { focus: step(focus) },
            Screen::Progress { .. } | Screen::ActionComplete { .. } | Screen::Error { .. } => {
                self.screen
            }
        };
    }

    fn handle_back(&mut self) -> MenuAction {
        match self.screen {
            Screen::ConfirmUninstall { return_to, .. }
            | Screen::ConfirmInstall { return_to, .. } => self.cancel_or_return(return_to),
            Screen::ParkedPopup { .. } => MenuAction::Dismiss,
            Screen::Recovery {
                focus, countdown_s, ..
            } => {
                self.screen = Screen::Recovery {
                    focus,
                    countdown_s,
                    paused: true,
                };
                MenuAction::None
            }
            Screen::Main { .. } | Screen::MainWithUsb { .. } => match self.default_os {
                DefaultOsChoice::Custom => MenuAction::BootInstalled,
                DefaultOsChoice::Stock => MenuAction::BootStock,
            },
            Screen::Error {
                can_return_to_menu: true,
                ..
            } => {
                self.return_to_screen(ReturnScreen::Main);
                MenuAction::None
            }
            Screen::Error {
                kind: ErrorScreenKind::UnsupportedStorage { .. },
                can_return_to_menu: false,
            } => MenuAction::Restart,
            Screen::Progress { .. }
            | Screen::ActionComplete { .. }
            | Screen::Error {
                can_return_to_menu: false,
                ..
            } => MenuAction::None,
        }
    }

    fn handle_ok_main_with_usb(&mut self, focus: usize) -> MenuAction {
        let usb_rows = if self.install_allowed() { 2 } else { 1 };
        if focus == 0 {
            if let Some(usb) = self.usb.clone() {
                MenuAction::TryUsb(Box::new(usb))
            } else {
                MenuAction::None
            }
        } else if self.install_allowed() && focus == 1 {
            if self.usb.is_some() {
                self.screen = Screen::ConfirmInstall {
                    focus: 0,
                    return_to: ReturnScreen::MainWithUsb,
                };
            }
            MenuAction::None
        } else if focus == usb_rows {
            MenuAction::BootInstalled
        } else if focus == usb_rows + 1 {
            MenuAction::BootStock
        } else if self.allow_uninstall && focus == usb_rows + 2 {
            self.screen = Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb,
            };
            MenuAction::None
        } else {
            MenuAction::None
        }
    }

    fn handle_ok_confirm_install(&mut self, focus: usize, return_to: ReturnScreen) -> MenuAction {
        if focus == 0 {
            return self.cancel_or_return(return_to);
        }
        let Some(usb) = self.usb.clone() else {
            return self.cancel_or_return(return_to);
        };
        let progress_kind = if self.is_first_time_install {
            ProgressKind::FirstTimeInstall
        } else if self.is_same_os_upgrade() {
            ProgressKind::Upgrading
        } else {
            ProgressKind::Installing
        };
        self.screen = Screen::Progress {
            kind: progress_kind,
            step_idx: 0,
            pct_override: None,
            eta_secs_override: None,
        };
        MenuAction::InstallUsb(Box::new(usb))
    }

    fn handle_ok(&mut self) -> MenuAction {
        match self.screen {
            Screen::Main { focus } => match focus {
                0 => MenuAction::BootInstalled,
                1 => MenuAction::BootStock,
                2 if self.allow_uninstall => {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::Main,
                    };
                    MenuAction::None
                }
                _ => MenuAction::None,
            },
            Screen::Recovery { focus, .. } => match focus {
                0 => MenuAction::BootStock,
                1 => MenuAction::BootInstalled,
                2 if self.allow_uninstall => {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::Recovery,
                    };
                    MenuAction::None
                }
                _ => MenuAction::None,
            },
            Screen::MainWithUsb { focus } => self.handle_ok_main_with_usb(focus),
            Screen::ConfirmUninstall { focus, return_to } => {
                if focus == 0 || !self.uninstall_ready() {
                    self.cancel_or_return(return_to)
                } else {
                    self.screen = Screen::Progress {
                        kind: ProgressKind::Uninstalling,
                        step_idx: 0,
                        pct_override: None,
                        eta_secs_override: None,
                    };
                    MenuAction::UninstallStock
                }
            }
            Screen::ConfirmInstall { focus, return_to } => {
                self.handle_ok_confirm_install(focus, return_to)
            }
            Screen::ParkedPopup { focus } => match focus {
                0 => MenuAction::Dismiss,
                1 => {
                    if let Some(usb) = self.usb.clone() {
                        MenuAction::TryUsb(Box::new(usb))
                    } else {
                        MenuAction::Dismiss
                    }
                }
                2 if self.install_allowed() => {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::ParkedPopup,
                    };
                    MenuAction::None
                }
                _ => MenuAction::Dismiss,
            },
            Screen::Progress { .. } => MenuAction::None,
            Screen::ActionComplete {
                kind,
                media_removed,
                ..
            } => {
                if !kind.requires_media_removal() || media_removed {
                    MenuAction::Restart
                } else {
                    MenuAction::None
                }
            }
            Screen::Error {
                can_return_to_menu, ..
            } => {
                if can_return_to_menu {
                    self.return_to_screen(ReturnScreen::Main);
                    MenuAction::None
                } else {
                    MenuAction::Restart
                }
            }
        }
    }

    /// Return `true` iff `input` can potentially emit an FMVSS 111 Reverse-guarded action
    /// (`BootStock`, `TryUsb`, `InstallUsb`, `UninstallStock`, `Restart`), allowing callers to
    /// skip redundant sysfs Reverse GPIO reads on non-action inputs (`Tick1s` outside active
    /// `Recovery`, `OkRelease`, rotary focus movement, media polls, etc.).
    pub fn input_needs_reverse_check(&self, input: &MenuInput) -> bool {
        match input {
            MenuInput::OkPress | MenuInput::Back => true,
            MenuInput::Tick1s => matches!(
                self.screen,
                Screen::Recovery { paused: false, .. }
                    | Screen::ActionComplete {
                        auto_restart_s: Some(_),
                        ..
                    }
            ),
            _ => false,
        }
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock and report whether
    /// any rendered menu state actually changed (`visual_changed == false` for no-op `Tick1s`,
    /// `OkRelease`, clamped scrolls past row ends, Reverse-suppressed clicks, or unchanged media
    /// polls), eliminating wasted full-screen `/dev/fb0` redraws.
    pub fn handle_input_with_change_report(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> (MenuAction, Option<MenuAction>, bool) {
        let prev_screen = self.screen;
        let prev_default = self.default_os;
        let prev_scratch_media = self.scratch_media;
        let prev_scratch_issue = self.scratch_issue;
        let prev_status_notice = self.status_notice.clone();
        let usb_would_change = match &input {
            MenuInput::UsbInserted(info) => self.usb.as_ref() != Some(info.as_ref()),
            MenuInput::UsbRemoved => self.usb.is_some(),
            _ => false,
        };
        let (act, suppressed) = self.handle_input_with_reverse_guard_report(input, reverse_engaged);
        let visual_changed = self.screen != prev_screen
            || self.default_os != prev_default
            || self.scratch_media != prev_scratch_media
            || self.scratch_issue != prev_scratch_issue
            || self.status_notice != prev_status_notice
            || usb_would_change;
        (act, suppressed, visual_changed)
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock, returning
    /// `(effective_action, suppressed_action)` so callers can log explicit
    /// `MZD_BOOT_REVERSE_SUPPRESSED` diagnostics strictly when an action was actually blocked
    /// (without spamming on `Tick1s` or navigation events while parked in Reverse).
    pub fn handle_input_with_reverse_guard_report(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> (MenuAction, Option<MenuAction>) {
        let prev_screen = self.screen;
        let act = self.handle_input(input);
        if reverse_engaged
            && !matches!(
                act,
                MenuAction::None
                    | MenuAction::BootInstalled
                    | MenuAction::PersistDefaultOs(_)
                    | MenuAction::Dismiss
                    | MenuAction::Preempted
            )
        {
            self.screen = prev_screen;
            return (MenuAction::None, Some(act));
        }
        (act, None)
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock:
    /// if Reverse gear is engaged and the event would trigger a flash or kexec action
    /// (`BootStock`, `TryUsb`, `InstallUsb`, `UninstallStock`), roll back any transition into
    /// input-locked `Screen::Progress` and suppress the action so the menu remains responsive.
    pub fn handle_input_with_reverse_guard(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> MenuAction {
        self.handle_input_with_reverse_guard_report(input, reverse_engaged)
            .0
    }
}
