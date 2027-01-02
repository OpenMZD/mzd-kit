// SPDX-License-Identifier: GPL-3.0-or-later
//! Commander input transitions, hotplug focus preservation, and FMVSS 111 Reverse interlock.

#![forbid(unsafe_code)]

use super::identity::DEFAULT_RECOVERY_COUNTDOWN_S;
use super::machine::MenuState;
use super::types::{
    DefaultOsChoice, ErrorScreenKind, InitialScreen, MainMenuItem, MenuAction, MenuInput,
    ProgressKind, ReturnScreen, Screen, UsbPickerIntent,
};
use std::time::Instant;

impl MenuState {
    /// Apply a requested `--initial-screen` after initial USB/scratch settle.
    /// Direct confirm screens (`ConfirmInstall` / `ConfirmRestore`) fall back cleanly to
    /// `Main` / `MainWithUsb` when their prerequisite (USB bundle / stock backup) is absent.
    pub fn apply_initial_screen(&mut self, initial: InitialScreen) {
        match initial {
            InitialScreen::Menu => {
                if matches!(self.screen, Screen::Main { .. }) && !self.usb_bundles.is_empty() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                }
            }
            InitialScreen::ConfirmInstall => {
                if self.usb_bundles.len() > 1 && self.install_allowed() {
                    self.screen = Screen::UsbPicker {
                        focus: 0,
                        intent: UsbPickerIntent::Install,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if !self.usb_bundles.is_empty() && self.install_allowed() {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if !self.usb_bundles.is_empty() {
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
                } else if !self.usb_bundles.is_empty() {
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
                if !self.usb_bundles.is_empty() {
                    Screen::MainWithUsb { focus: 0 }
                } else {
                    Screen::Main { focus: 0 }
                }
            }
            ReturnScreen::UsbPicker { from_caller } => {
                if self.usb_bundles.len() > 1 {
                    Screen::UsbPicker {
                        focus: self.selected_usb.min(self.usb_bundles.len() - 1),
                        intent: UsbPickerIntent::Install,
                        return_to: if from_caller {
                            ReturnScreen::ExitToCaller
                        } else {
                            ReturnScreen::MainWithUsb
                        },
                    }
                } else if !self.usb_bundles.is_empty() {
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
            ReturnScreen::UsbPicker { from_caller }
                if self.usb_bundles.len() <= 1 && from_caller =>
            {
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

    /// Apply one Commander/hotplug/timer event at the current monotonic instant and return the
    /// resulting action (if any).
    pub fn handle_input(&mut self, input: MenuInput) -> MenuAction {
        self.handle_input_at(input, Instant::now())
    }

    /// Deterministic timestamped variant of [`Self::handle_input`] enforcing the bounded
    /// post-USB-mutation Commander Push inhibit window at monotonic instant `now`.
    pub fn handle_input_at(&mut self, input: MenuInput, now: Instant) -> MenuAction {
        self.clear_expired_usb_press_inhibit(now);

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
                } = &self.screen
                {
                    self.screen = Screen::ActionComplete {
                        kind: *kind,
                        media_removed: true,
                        auto_restart_s: *auto_restart_s,
                    };
                }
                MenuAction::None
            }
            MenuInput::Tick1s => self.handle_tick_1s(),
            MenuInput::UsbInserted(bundles) => self.handle_usb_inserted(bundles, now),
            MenuInput::UsbRemoved => self.handle_usb_removed(now),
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
                if self.is_usb_press_inhibited_at(now) {
                    return MenuAction::None;
                }
                self.status_notice = None;
                self.handle_ok()
            }
        }
    }

    fn handle_tick_1s(&mut self) -> MenuAction {
        match &self.screen {
            Screen::Recovery {
                focus,
                countdown_s,
                paused,
            } => {
                if !paused {
                    if *countdown_s <= 1 {
                        return MenuAction::BootStock;
                    }
                    self.screen = Screen::Recovery {
                        focus: *focus,
                        countdown_s: *countdown_s - 1,
                        paused: false,
                    };
                }
            }
            Screen::ActionComplete {
                kind,
                media_removed,
                auto_restart_s: Some(secs),
            } if !kind.requires_media_removal() || *media_removed => {
                if *secs <= 1 {
                    return MenuAction::Restart;
                }
                self.screen = Screen::ActionComplete {
                    kind: *kind,
                    media_removed: *media_removed,
                    auto_restart_s: Some(*secs - 1),
                };
            }
            _ => {}
        }
        MenuAction::None
    }

    fn handle_favorite(&mut self) -> MenuAction {
        let target = match self.focused_main_item() {
            Some(MainMenuItem::BootInstalled) => Some(DefaultOsChoice::Custom),
            Some(MainMenuItem::BootStock) => Some(DefaultOsChoice::Stock),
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
        match &self.screen {
            Screen::Main { focus } => {
                self.screen = Screen::Main {
                    focus: step(*focus),
                };
            }
            Screen::Recovery {
                focus, countdown_s, ..
            } => {
                self.screen = Screen::Recovery {
                    focus: step(*focus),
                    countdown_s: *countdown_s,
                    paused: true,
                };
            }
            Screen::MainWithUsb { focus } => {
                self.screen = Screen::MainWithUsb {
                    focus: step(*focus),
                };
            }
            Screen::UsbPicker {
                focus,
                intent,
                return_to,
            } => {
                self.screen = Screen::UsbPicker {
                    focus: step(*focus),
                    intent: *intent,
                    return_to: *return_to,
                };
            }
            Screen::ConfirmUninstall { focus, return_to } => {
                let next_focus = if self.uninstall_ready() {
                    step(*focus)
                } else {
                    0
                };
                self.screen = Screen::ConfirmUninstall {
                    focus: next_focus,
                    return_to: *return_to,
                };
            }
            Screen::ConfirmInstall { focus, return_to } => {
                self.screen = Screen::ConfirmInstall {
                    focus: step(*focus),
                    return_to: *return_to,
                };
            }
            Screen::ParkedPopup { focus } => {
                self.screen = Screen::ParkedPopup {
                    focus: step(*focus),
                };
            }
            Screen::Progress { .. } | Screen::ActionComplete { .. } | Screen::Error { .. } => {}
        }
    }

    fn handle_back(&mut self) -> MenuAction {
        match &self.screen {
            Screen::ConfirmUninstall { return_to, .. }
            | Screen::ConfirmInstall { return_to, .. }
            | Screen::UsbPicker { return_to, .. } => {
                let target = *return_to;
                self.cancel_or_return(target)
            }
            Screen::ParkedPopup { .. } => MenuAction::Dismiss,
            Screen::Recovery {
                focus, countdown_s, ..
            } => {
                self.screen = Screen::Recovery {
                    focus: *focus,
                    countdown_s: *countdown_s,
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

    fn handle_ok_main_menu(&mut self, return_to: ReturnScreen) -> MenuAction {
        match self.focused_main_item() {
            Some(MainMenuItem::BootInstalled) => MenuAction::BootInstalled,
            Some(MainMenuItem::BootStock) => MenuAction::BootStock,
            Some(MainMenuItem::RestoreFactory) if self.allow_uninstall => {
                self.screen = Screen::ConfirmUninstall {
                    focus: 0,
                    return_to,
                };
                MenuAction::None
            }
            Some(MainMenuItem::TryUsb) => {
                if self.usb_bundles.len() > 1 {
                    let focus = self.selected_usb.min(self.usb_bundles.len() - 1);
                    self.screen = Screen::UsbPicker {
                        focus,
                        intent: UsbPickerIntent::Try,
                        return_to: ReturnScreen::MainWithUsb,
                    };
                    MenuAction::None
                } else {
                    self.usb()
                        .cloned()
                        .map_or(MenuAction::None, |usb| MenuAction::TryUsb(Box::new(usb)))
                }
            }
            Some(MainMenuItem::InstallUsb) if self.install_allowed() => {
                if self.usb_bundles.len() > 1 {
                    let focus = self.selected_usb.min(self.usb_bundles.len() - 1);
                    self.screen = Screen::UsbPicker {
                        focus,
                        intent: UsbPickerIntent::Install,
                        return_to: ReturnScreen::MainWithUsb,
                    };
                } else if !self.usb_bundles.is_empty() {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::MainWithUsb,
                    };
                }
                MenuAction::None
            }
            _ => MenuAction::None,
        }
    }

    fn handle_ok_usb_picker(
        &mut self,
        focus: usize,
        intent: UsbPickerIntent,
        return_to: ReturnScreen,
    ) -> MenuAction {
        if self.usb_bundles.is_empty() {
            return self.cancel_or_return(return_to);
        }
        let idx = focus.min(self.usb_bundles.len() - 1);
        self.selected_usb = idx;
        let Some(usb) = self.usb_bundles.get(idx).cloned() else {
            return self.cancel_or_return(return_to);
        };
        match intent {
            UsbPickerIntent::Try => MenuAction::TryUsb(Box::new(usb)),
            UsbPickerIntent::Install => {
                self.screen = Screen::ConfirmInstall {
                    focus: 0,
                    return_to: ReturnScreen::UsbPicker {
                        from_caller: return_to == ReturnScreen::ExitToCaller,
                    },
                };
                MenuAction::None
            }
        }
    }

    fn handle_ok_confirm_install(&mut self, focus: usize, return_to: ReturnScreen) -> MenuAction {
        if focus == 0 {
            return self.cancel_or_return(return_to);
        }
        let Some(usb) = self.usb().cloned() else {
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
        match &self.screen {
            Screen::Main { .. } => self.handle_ok_main_menu(ReturnScreen::Main),
            Screen::Recovery { focus, .. } => match *focus {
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
            Screen::MainWithUsb { .. } => self.handle_ok_main_menu(ReturnScreen::MainWithUsb),
            Screen::UsbPicker {
                focus,
                intent,
                return_to,
            } => {
                let (focus, intent, return_to) = (*focus, *intent, *return_to);
                self.handle_ok_usb_picker(focus, intent, return_to)
            }
            Screen::ConfirmUninstall { focus, return_to } => {
                let focus = *focus;
                let return_to = *return_to;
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
                let focus = *focus;
                let return_to = *return_to;
                self.handle_ok_confirm_install(focus, return_to)
            }
            Screen::ParkedPopup { focus } => match *focus {
                0 => MenuAction::Dismiss,
                1 => {
                    if let Some(usb) = self.usb().cloned() {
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
                if !kind.requires_media_removal() || *media_removed {
                    MenuAction::Restart
                } else {
                    MenuAction::None
                }
            }
            Screen::Error {
                can_return_to_menu, ..
            } => {
                if *can_return_to_menu {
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
    /// `OkRelease`, clamped scrolls past row ends, Reverse-suppressed clicks, USB press-inhibited
    /// clicks, or unchanged media polls), eliminating wasted full-screen `/dev/fb0` redraws.
    pub fn handle_input_with_change_report(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> (MenuAction, Option<MenuAction>, bool) {
        self.handle_input_with_change_report_at(input, reverse_engaged, Instant::now())
    }

    /// Deterministic timestamped variant of [`Self::handle_input_with_change_report`].
    pub fn handle_input_with_change_report_at(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
        now: Instant,
    ) -> (MenuAction, Option<MenuAction>, bool) {
        let prev_screen = self.screen.clone();
        let prev_default = self.default_os;
        let prev_scratch_media = self.scratch_media;
        let prev_scratch_issue = self.scratch_issue;
        let prev_status_notice = self.status_notice.clone();
        let usb_would_change = match &input {
            MenuInput::UsbInserted(bundles) => &self.usb_bundles != bundles,
            MenuInput::UsbRemoved => !self.usb_bundles.is_empty(),
            _ => false,
        };
        let (act, suppressed) =
            self.handle_input_with_reverse_guard_report_at(input, reverse_engaged, now);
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
        self.handle_input_with_reverse_guard_report_at(input, reverse_engaged, Instant::now())
    }

    /// Deterministic timestamped variant of [`Self::handle_input_with_reverse_guard_report`].
    pub fn handle_input_with_reverse_guard_report_at(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
        now: Instant,
    ) -> (MenuAction, Option<MenuAction>) {
        let prev_screen = self.screen.clone();
        let act = self.handle_input_at(input, now);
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
