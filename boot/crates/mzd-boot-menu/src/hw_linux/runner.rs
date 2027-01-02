// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux standalone hardware menu runtime (`StandaloneMenuSession`).

use super::bench_stdin::BenchStdinGuard;
use super::diag_flusher::LiveDiagLogFlusher;
use super::drm_display::{StandaloneDisplay, StandaloneMenuGuard};
use super::exit_handoff::{apply_exit_display_state, finalize_display_handoff};
use super::gpio_lvds::{
    authorize_usb_devices_best_effort, ensure_gpio_input,
    ensure_stock_wdi_disable_high_best_effort, initial_last_sent_brightness,
    send_lvds_brightness_write_only, wake_lvds_backlight_write_only, LvdsWakeRetry, REVERSE_GPIO,
};
use super::scratch_scanner::LiveScratchScanner;
use super::sysfs::{block_disk_name_from_dev_path, is_removable_disk_absent_or_empty};
use super::usb_scanner::{LiveUsbScanner, UsbScanEvent};
use super::vip_keepalive::VipKeepalive;
use super::vip_protocol::VIP_MENU_IDLE_SLEEP_MS;
use super::{
    is_reverse_gpio_engaged, should_poll_scratch_scanner, should_reset_scratch_on_transition,
    MenuDisplayBackend, StandaloneMenuConfig, StandaloneMenuOutcome,
};
use crate::render::{render_menu, Canvas};
use crate::state::{DefaultOsChoice, InitialScreen, MenuAction, MenuInput, MenuState};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

fn apply_usb_scan_event(
    ev: UsbScanEvent,
    recovered_stock_toob: &mut Option<PathBuf>,
    state: &mut MenuState,
    now: Instant,
) -> MenuInput {
    match ev {
        UsbScanEvent::Inserted {
            bundles,
            recovered_stock_toob: staged,
        } => {
            if recovered_stock_toob.is_none() {
                if let Some(path) = staged {
                    *recovered_stock_toob = Some(path);
                    state.set_allow_install_at(true, now);
                }
            }
            MenuInput::UsbInserted(bundles)
        }
        UsbScanEvent::Removed => MenuInput::UsbRemoved,
    }
}

struct StandaloneMenuSession {
    vip: VipKeepalive,
    scanner: LiveUsbScanner,
    scratch_scanner: LiveScratchScanner,
    diag_flusher: LiveDiagLogFlusher,
    recovered_stock_toob: Option<PathBuf>,
    watched_disk: Option<String>,
    watched_media_removed: bool,
    disp: StandaloneDisplay,
    canvas: Canvas,
    last_sent_brightness: u16,
    lvds_wake_retry: LvdsWakeRetry,
    bench_stdin: Option<BenchStdinGuard>,
    last_sec: Instant,
    last_atod: Instant,
    last_usb: Instant,
    last_diag_flush: Instant,
    force_media_poll: bool,
}

impl StandaloneMenuSession {
    fn open(
        state: &mut MenuState,
        cfg: &StandaloneMenuConfig,
        existing_fb0: Option<crate::fbdev::Fb0Display>,
    ) -> Result<Self, String> {
        crate::diag_log::init_session("mzd-boot-menu");
        let mut vip = VipKeepalive::open();
        vip.link.seed_illumination(cfg.initial_illumination);
        ensure_gpio_input(REVERSE_GPIO, &["Reverse"]);
        if cfg.display_backend == MenuDisplayBackend::Fb0 {
            ensure_stock_wdi_disable_high_best_effort();
            authorize_usb_devices_best_effort();
        }

        let mut scanner = LiveUsbScanner::new();
        let scratch_scanner = LiveScratchScanner::new();
        let diag_flusher = LiveDiagLogFlusher::new();
        let mut recovered_stock_toob: Option<PathBuf> = None;

        // Immediately pump startup VIP frames so active-mode watchdog gets an instant 0x0030.
        vip.pump_discard();

        if !cfg.skip_initial_screen_override {
            if cfg.initial_screen == InitialScreen::ConfirmInstall {
                Self::settle_confirm_install_usb(
                    &mut vip,
                    &mut scanner,
                    &mut recovered_stock_toob,
                    state,
                    cfg,
                );
                state.apply_initial_screen(InitialScreen::ConfirmInstall);
            } else {
                // Paint Main / ConfirmRestore IMMEDIATELY (0 ms pre-paint USB/scratch block!):
                // LiveUsbScanner and (strictly on ConfirmUninstall) LiveScratchScanner launch
                // asynchronously on tick 0 via non-blocking `try_recv()` background workers.
                state.apply_initial_screen(cfg.initial_screen);
            }
        }

        let watched_disk = cfg
            .watch_removed_dev
            .as_deref()
            .and_then(block_disk_name_from_dev_path);
        let watched_media_removed =
            Self::check_initial_watched_media(state, watched_disk.as_deref());

        vip.pump_discard();
        let mut disp = StandaloneDisplay::open(cfg, existing_fb0)?;
        let mut canvas = Canvas::new();
        render_menu(state, &mut canvas);
        let wake_lvds = !cfg.lvds_already_awake;
        let initial_brightness = vip.link.illumination.wake_brightness();
        disp.present(&canvas, wake_lvds.then_some(initial_brightness))?;
        vip.pump_discard();

        let mut lvds_wake_retry = LvdsWakeRetry::new();
        if wake_lvds {
            lvds_wake_retry.arm(disp.modeset_at().unwrap_or_else(Instant::now));
        }

        // Strictly opt-in HIL/bench serial stdin input (`--bench-stdin`, ONLY passed by init when
        // `/proc/cmdline` contains `mzd.bench=1`). On every production boot (`bench_stdin == false`),
        // fd 0 is NEVER touched (zero tcgetattr/tcsetattr/fcntl/read calls).
        let bench_stdin = if cfg.bench_stdin {
            let guard = BenchStdinGuard::enter_stdin();
            if guard.is_ready() {
                eprintln!("MZD_BOOT_BENCH_STDIN: ready");
            } else {
                guard.log_not_ready();
            }
            Some(guard)
        } else {
            None
        };

        let last_sent_brightness = initial_last_sent_brightness(
            wake_lvds,
            initial_brightness,
            cfg.initial_lvds_brightness,
        );
        let now = Instant::now();
        Ok(Self {
            vip,
            scanner,
            scratch_scanner,
            diag_flusher,
            recovered_stock_toob,
            watched_disk,
            watched_media_removed,
            disp,
            canvas,
            last_sent_brightness,
            lvds_wake_retry,
            bench_stdin,
            last_sec: now,
            last_atod: now,
            last_usb: now,
            last_diag_flush: now,
            // Kick off first async USB / (if ConfirmUninstall) scratch worker on tick 0 immediately!
            force_media_poll: true,
        })
    }

    fn settle_confirm_install_usb(
        vip: &mut VipKeepalive,
        scanner: &mut LiveUsbScanner,
        recovered_stock_toob: &mut Option<PathBuf>,
        state: &mut MenuState,
        cfg: &StandaloneMenuConfig,
    ) {
        // Bounded USB enumeration settle (~2 s default, up to 5 s) so newly-booted USB
        // sticks appear before first paint (going directly to `Install <Name>?` without
        // flashing Main Menu). Periodically re-authorize USB devices (~200 ms) on Stock
        // 3.0.35 Fb0 so hubs that finish enumerating mid-settle get authorized immediately!
        let settle_budget = Duration::from_millis(cfg.usb_settle_ms.min(5_000));
        let settle_start = Instant::now();
        let mut last_usb_auth = Instant::now();
        if cfg.display_backend == MenuDisplayBackend::Fb0 {
            authorize_usb_devices_best_effort();
        }
        loop {
            let now = Instant::now();
            if cfg.display_backend == MenuDisplayBackend::Fb0
                && now.saturating_duration_since(last_usb_auth) >= Duration::from_millis(200)
            {
                authorize_usb_devices_best_effort();
                last_usb_auth = now;
            }
            let fallback_dst = if recovered_stock_toob.is_none() {
                cfg.stock_toob_fallback_dst.as_deref()
            } else {
                None
            };
            let usb_ev = scanner.poll_with_keepalive(fallback_dst, || vip.pump_discard());
            if let Some(ev) = usb_ev {
                if let MenuInput::UsbInserted(bundles) =
                    apply_usb_scan_event(ev, recovered_stock_toob, state, now)
                {
                    state.set_usb_bundles(bundles);
                    break;
                }
            }
            if now.saturating_duration_since(settle_start) >= settle_budget {
                break;
            }
            vip.pump_discard();
            thread::sleep(Duration::from_millis(40));
        }
    }

    fn check_initial_watched_media(state: &mut MenuState, watched_disk: Option<&str>) -> bool {
        if let Some(disk) = watched_disk {
            if is_removable_disk_absent_or_empty(disk) {
                let _ = state.handle_input(MenuInput::WatchedMediaRemoved);
                return true;
            }
        } else if matches!(
            state.screen,
            crate::state::Screen::ActionComplete {
                kind,
                media_removed: false,
                ..
            } if kind.requires_media_removal()
        ) {
            // No-deadlock fallback: if no watchable disk handle was provided on a media-removal-
            // gated completion screen (`Restore`), unlock Restart now.
            let _ = state.handle_input(MenuInput::WatchedMediaRemoved);
            return true;
        }
        false
    }

    fn sync_lvds_and_harvest_workers(
        &mut self,
        state: &mut MenuState,
        now: Instant,
        events: &mut Vec<MenuInput>,
    ) {
        // Dynamically apply Stock 74.00.324A Day/Night + dimmer LVDS PWM on every change from
        // VIP `0x00e0` / `0x0118` (no coarse deadband that would swallow 10..=1500 night steps).
        if let Some(target_lvl) = self.vip.link.desired_lvds_brightness {
            if target_lvl != self.last_sent_brightness {
                send_lvds_brightness_write_only(target_lvl);
                self.last_sent_brightness = target_lvl;
            }
        }
        // Single idempotent Pass 2 LVDS HDCP-off + wake ~150 ms after first modeset so even
        // slow warm-kexec MAX9259 GMSL pixel-clock relocks always clear RGB HDCP snow while
        // preserving the current Day/Night brightness level.
        if self.lvds_wake_retry.take_due(now) {
            wake_lvds_backlight_write_only(self.last_sent_brightness);
        }

        // Always harvest completed background worker results non-blockingly (`try_recv()`,
        // 0 ms stall, 0 sysfs I/O) on every tick so completion latency is < 16 ms!
        self.diag_flusher.try_collect_in_flight();
        let (usb_done, usb_probe_next) = self.scanner.try_collect_in_flight();
        if let Some(ev) = usb_done {
            events.push(apply_usb_scan_event(
                ev,
                &mut self.recovered_stock_toob,
                state,
                now,
            ));
        }
        if usb_probe_next {
            self.force_media_poll = true;
        }
        let mut scratch_done_events = Vec::new();
        let scratch_probe_next = self
            .scratch_scanner
            .try_collect_in_flight(&mut scratch_done_events);
        events.extend(scratch_done_events);
        if scratch_probe_next {
            self.force_media_poll = true;
        }
    }

    fn poll_media_and_timers(
        &mut self,
        state: &mut MenuState,
        cfg: &StandaloneMenuConfig,
        now: Instant,
        events: &mut Vec<MenuInput>,
    ) {
        if self.force_media_poll
            || now.saturating_duration_since(self.last_usb) >= Duration::from_millis(250)
        {
            self.force_media_poll = false;
            // Skip redundant `/sys/bus/usb/devices` walks on steady `ConfirmInstall` once the
            // verified USB bundle is already mounted (eliminates 4 Hz synchronous sysfs scans).
            let skip_usb_auth = matches!(
                state.screen,
                crate::state::Screen::ConfirmInstall { .. }
                    | crate::state::Screen::UsbPicker { .. }
            ) && state.usb().is_some();
            if cfg.display_backend == MenuDisplayBackend::Fb0 && !skip_usb_auth {
                authorize_usb_devices_best_effort();
            }
            if !self.watched_media_removed {
                if let Some(ref disk) = self.watched_disk {
                    if is_removable_disk_absent_or_empty(disk) {
                        self.watched_media_removed = true;
                        events.push(MenuInput::WatchedMediaRemoved);
                    }
                }
            }
            if !matches!(
                state.screen,
                crate::state::Screen::ActionComplete { .. } | crate::state::Screen::Error { .. }
            ) {
                let on_confirm_uninstall =
                    should_poll_scratch_scanner(state.allow_uninstall, &state.screen);
                // Never race `LiveUsbScanner` unmount/mount against an active `LiveScratchScanner`
                // or `LiveDiagLogFlusher` job (which may be briefly remounting `scanner.mount_dir()`).
                if !self.scratch_scanner.is_busy() && !self.diag_flusher.is_busy() {
                    let fallback_dst = if self.recovered_stock_toob.is_none() {
                        cfg.stock_toob_fallback_dst.as_deref()
                    } else {
                        None
                    };
                    // On `ConfirmUninstall`, still detect unplug of any already-mounted USB
                    // stick, but do NOT spawn a new 2 s OS SHA-256 job so `LiveScratchScanner`
                    // unlocks Restore Factory immediately!
                    let (usb_ev, next_usb) = self
                        .scanner
                        .poll_nonblocking(fallback_dst, !on_confirm_uninstall);
                    if let Some(ev) = usb_ev {
                        events.push(apply_usb_scan_event(
                            ev,
                            &mut self.recovered_stock_toob,
                            state,
                            now,
                        ));
                    }
                    if next_usb {
                        self.force_media_poll = true;
                    }
                }
                // Gate `LiveScratchScanner` STRICTLY to `Screen::ConfirmUninstall`: ZERO RW
                // mounts, ZERO FAT32 `statvfs` scans, and ZERO `.mzd-boot-probe` fsyncs on
                // `Main`, `MainWithUsb`, `Recovery`, or `ConfirmInstall`!
                if on_confirm_uninstall && !self.scanner.is_busy() && !self.diag_flusher.is_busy() {
                    let active_usb = self
                        .scanner
                        .mounted_dev()
                        .map(|d| (d, self.scanner.mount_dir()));
                    let mut scratch_events = Vec::new();
                    self.scratch_scanner
                        .poll_nonblocking(active_usb, &mut scratch_events);
                    events.extend(scratch_events);
                }
            }
            self.last_usb = Instant::now();
        }
        // Non-blocking ~5 s periodic flush of Stage 2 diagnostic log to any armed FAT32 USB
        // stick carrying regular non-symlink `MZD_DRIVE_DIAG` (0 ms VIP thread stall!).
        if now.saturating_duration_since(self.last_diag_flush)
            >= crate::diag_log::PERIODIC_FLUSH_INTERVAL
            && !self.diag_flusher.is_busy()
            && !self.scanner.is_busy()
            && !self.scratch_scanner.is_busy()
        {
            let active_usb = self
                .scanner
                .mounted_dev()
                .map(|d| (d, self.scanner.mount_dir()));
            self.diag_flusher.poll_nonblocking(active_usb);
            self.last_diag_flush = now;
        }
        if now.saturating_duration_since(self.last_atod) >= Duration::from_secs(2) {
            self.vip.link.enqueue_battery_poll();
            self.last_atod = now;
        }
        if now.saturating_duration_since(self.last_sec) >= Duration::from_secs(1) {
            events.push(MenuInput::Tick1s);
            self.last_sec = now;
        }
    }

    fn dispatch_events<F>(
        &mut self,
        state: &mut MenuState,
        on_default_changed: &mut F,
        events: &mut Vec<MenuInput>,
        dirty: &mut bool,
    ) -> Option<MenuAction>
    where
        F: FnMut(DefaultOsChoice) -> Result<(), String>,
    {
        for ev in events.drain(..) {
            let dispatch_now = Instant::now();
            let prev_screen = state.screen.clone();
            if matches!(ev, MenuInput::OkPress) {
                if let Some(rem) = state.usb_press_inhibit_remaining(dispatch_now) {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_PRESS_INHIBITED: screen={:?} remaining_ms={}",
                        state.screen,
                        rem.as_millis()
                    ));
                }
            }
            let rev = if state.input_needs_reverse_check(&ev) {
                is_reverse_gpio_engaged()
            } else {
                false
            };
            let prev_default = state.default_os;
            let (act, suppressed, visual_changed) =
                state.handle_input_with_change_report_at(ev, rev, dispatch_now);
            if let Some(ref sup) = suppressed {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_REVERSE_SUPPRESSED: action={} screen={:?}",
                    sup.log_label(),
                    state.screen
                ));
            }
            if visual_changed {
                *dirty = true;
            }
            // Clear cached `LiveScratchScanner` & `MenuState` scratch state upon leaving
            // `ConfirmUninstall` (except when committing `UninstallStock`) so unplugging the
            // scratch drive while on `Main` never leaves a stale Ready handle on re-entry!
            if should_reset_scratch_on_transition(&prev_screen, &state.screen, &act) {
                let vip = &mut self.vip;
                self.scratch_scanner
                    .reset_on_leave_confirm_uninstall(|| vip.pump_discard());
                state.scratch_media = None;
                state.scratch_issue = None;
            }
            // Kick off scratch probing immediately upon entering `ConfirmUninstall` (instead
            // of waiting up to 250 ms for the next timer tick).
            if !matches!(prev_screen, crate::state::Screen::ConfirmUninstall { .. })
                && matches!(state.screen, crate::state::Screen::ConfirmUninstall { .. })
            {
                self.force_media_poll = true;
            }
            if let MenuAction::PersistDefaultOs(choice) = act {
                crate::diag_log::log_stderr(&format!("MZD_BOOT_MENU_ACTION: {}", act.log_label()));
                if let Err(err) = on_default_changed(choice) {
                    crate::diag_log::log_stderr(&format!("MZD_BOOT_DEFAULT_PERSIST_ERR: {err}"));
                    state.default_os = prev_default;
                    state.status_notice = Some("Could not save default.".to_string());
                    *dirty = true;
                } else if state.status_notice.take().is_some() {
                    *dirty = true;
                }
                continue;
            }
            if act != MenuAction::None {
                return Some(act);
            }
        }
        None
    }

    fn finish_action(mut self, state: &MenuState, act: MenuAction) -> StandaloneMenuOutcome {
        crate::diag_log::log_stderr(&format!("MZD_BOOT_MENU_ACTION: {}", act.log_label()));
        let keep_usb = matches!(act, MenuAction::TryUsb(_) | MenuAction::InstallUsb(_));
        let keep_progress_display =
            matches!(act, MenuAction::InstallUsb(_) | MenuAction::UninstallStock);
        let mut lvds_blanked = apply_exit_display_state(
            &mut self.disp,
            &mut self.canvas,
            state,
            &act,
            keep_progress_display,
        );
        // Cleanly cancel & join any in-flight background workers BEFORE taking
        // ownership of mounts or returning (`diag_flusher` & `scratch_scanner` first
        // so any brief remount on `scanner.mount_dir()` completes before `scanner`
        // hands off or unmounts!).
        let vip = &mut self.vip;
        self.diag_flusher.join_with_keepalive(|| vip.pump_discard());
        self.scratch_scanner
            .cancel_and_join_with_keepalive(|| vip.pump_discard());
        self.scanner
            .cancel_and_join_with_keepalive(|| vip.pump_discard());
        let (usb_mount_dir, usb_dev) = if keep_usb {
            match self.scanner.take_mount_dir_and_dev() {
                Some((dir, dev)) => (Some(dir), Some(PathBuf::from(dev))),
                None => (None, None),
            }
        } else {
            self.scanner.unmount_current();
            (None, None)
        };
        let (drm_guard, fb0_guard) =
            finalize_display_handoff(self.disp, &act, keep_progress_display, &mut lvds_blanked);
        let scratch_dev = self.scratch_scanner.active_dev().map(PathBuf::from);
        StandaloneMenuOutcome {
            action: act,
            scratch_dev,
            usb_dev,
            recovered_stock_toob: self.recovered_stock_toob,
            last_battery_mv: self.vip.link.last_battery_mv,
            lvds_blanked,
            illumination: self.vip.link.illumination,
            last_lvds_brightness: self.last_sent_brightness,
            _guard: StandaloneMenuGuard {
                usb_mount_dir,
                _drm_display: drm_guard,
                fb0_display: fb0_guard,
            },
        }
    }
}

pub(super) fn run_standalone_menu_linux<F>(
    state: &mut MenuState,
    cfg: &StandaloneMenuConfig,
    existing_fb0: Option<crate::fbdev::Fb0Display>,
    mut on_default_changed: F,
) -> Result<StandaloneMenuOutcome, String>
where
    F: FnMut(DefaultOsChoice) -> Result<(), String>,
{
    let mut session = StandaloneMenuSession::open(state, cfg, existing_fb0)?;
    let mut events = Vec::new();

    loop {
        let now = Instant::now();
        let mut dirty = false;

        let vip_stats = session.vip.pump(&mut events);
        if let Some(ref mut stdin_guard) = session.bench_stdin {
            stdin_guard.poll(&mut events, now);
        }
        session.sync_lvds_and_harvest_workers(state, now, &mut events);
        session.poll_media_and_timers(state, cfg, now, &mut events);

        if let Some(act) =
            session.dispatch_events(state, &mut on_default_changed, &mut events, &mut dirty)
        {
            return Ok(session.finish_action(state, act));
        }

        if dirty {
            render_menu(state, &mut session.canvas);
            session.disp.present(&session.canvas, None)?;
        }
        if !dirty && !vip_stats.is_busy() {
            thread::sleep(Duration::from_millis(VIP_MENU_IDLE_SLEEP_MS));
        }
    }
}
