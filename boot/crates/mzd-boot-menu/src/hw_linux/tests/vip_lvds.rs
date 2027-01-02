// SPDX-License-Identifier: GPL-3.0-or-later
//! VIP SPI protocol, LVDS GPIO/wake, headless prompt, bundle staging, and non-blocking job tests.

use super::super::*;
use super::sample_usb_bundle;
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn vip_menu_link_decodes_commander_keys_and_rejects_bad_spidev() {
    assert!(validate_vip_spi_dev("/dev/spidev1.0").is_ok());
    assert!(validate_vip_spi_dev("/dev/spidev2.0").is_err());
    let bad_bus0 = format!("/dev/{}0.0", "spidev");
    assert!(validate_vip_spi_dev(&bad_bus0).is_err());

    let mut link = VipMenuLink::new();
    let mut out = Vec::new();

    // Rotary CW 2 steps
    let f_cw = encode_vip_frame(0x0086, &[2]);
    link.on_rx_frame(&f_cw, false, &mut out);
    assert_eq!(out, vec![MenuInput::RotateCw, MenuInput::RotateCw]);
    out.clear();

    // Back press + hold deduplication
    let f_back = encode_vip_frame(0x00b3, &[1]);
    link.on_rx_frame(&f_back, false, &mut out);
    link.on_rx_frame(&f_back, false, &mut out);
    assert_eq!(out, vec![MenuInput::Back]);
    out.clear();

    // OK press (0x00ab) + All Released (0x008a)
    let f_ok = encode_vip_frame(0x00ab, &[1]);
    link.on_rx_frame(&f_ok, false, &mut out);
    let f_rel = encode_vip_frame(0x008a, &[]);
    link.on_rx_frame(&f_rel, false, &mut out);
    assert_eq!(out, vec![MenuInput::OkPress, MenuInput::OkRelease]);
    out.clear();

    // Physical ★ Favorites button (`0x00a9`) press + repeat deduplication
    let f_fav = encode_vip_frame(VIP_MSG_FAVORITES_BTN, &[1]);
    link.on_rx_frame(&f_fav, false, &mut out);
    link.on_rx_frame(&f_fav, false, &mut out);
    assert_eq!(out, vec![MenuInput::Favorite]);
    out.clear();

    // Day/Night LVDS brightness via HEC `0x0118` (11-byte Mazda frame) on Stock 74.00.324A curves.
    assert_eq!(
        link.illumination.wake_brightness(),
        LVDS_BRIGHTNESS_WAKE_SAFE
    );
    let f_trunc = encode_vip_frame(VIP_MSG_HEC_ILLUMINATION_STATUS, &[0x1f, 0, 1, 1, 50, 0]);
    link.on_rx_frame(&f_trunc, false, &mut out);
    assert_eq!(link.illumination.desired_lvds_brightness, None);
    let f_day = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 0, 100, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_day, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_DAY)
    );
    let f_night_mid = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 64, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_night_mid, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_DEFAULT),
        "night midpoint dimmer (64%) must hit exact Stock 74.00.324A NP0 (150)"
    );
    let f_night_max = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 100, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_night_max, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_MAX),
        "night max dimmer (100%) must hit exact Stock 74.00.324A NP5 (1500)"
    );
    let f_cancel = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 28, 1, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_cancel, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_DAY),
        "dimmer cancel must restore full Stock DP5 daytime brightness (9800)"
    );
}

#[test]
fn headless_stdin_prompt_matches_frozen_exit_codes() {
    let usb = sample_usb_bundle("/mnt/usb", "myos", "MyOS", "1.0");

    // 1. Default Cancel -> 'p' exits 0 (EXIT_DISMISS)
    let mut st1 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
    let (code, _) = run_stdin_prompt_headless(&mut st1, &mut Cursor::new(b"po")).unwrap();
    assert_eq!(code, EXIT_DISMISS);

    // 2. Rotate CW -> Try -> 'p' exits 10 (EXIT_TRY_USB)
    let mut st2 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
    let (code, _) = run_stdin_prompt_headless(&mut st2, &mut Cursor::new(b"+p")).unwrap();
    assert_eq!(code, EXIT_TRY_USB);

    // 3. Rotate CW x2 -> Install -> ConfirmInstall (Cancel default) -> Rotate CW -> Install -> exits 11
    let mut st3 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb.clone(), true);
    let (code, _) = run_stdin_prompt_headless(&mut st3, &mut Cursor::new(b"++p+p")).unwrap();
    assert_eq!(code, EXIT_INSTALL_USB);

    // 4. Preempted ('q' or EOF) -> exits 12 (EXIT_PREEMPTED)
    let mut st4 = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb, true);
    let (code, _) = run_stdin_prompt_headless(&mut st4, &mut Cursor::new(b"q")).unwrap();
    assert_eq!(code, EXIT_PREEMPTED);
}

#[test]
fn standalone_menu_config_defaults_bench_stdin_false() {
    let cfg = StandaloneMenuConfig::default();
    assert!(!cfg.bench_stdin);
    assert_eq!(cfg.initial_screen, InitialScreen::Menu);
    assert_eq!(cfg.usb_settle_ms, DEFAULT_USB_SETTLE_MS);
}

#[test]
fn lvds_wake_retry_fires_once_after_delay_and_uses_saturating_time() {
    assert_eq!(LVDS_GMSL_SETTLE_MS, 100);
    assert_eq!(LVDS_WAKE_RETRY_DELAY_MS, 150);

    let t0 = Instant::now();
    let mut retry = LvdsWakeRetry::new();
    assert!(!retry.is_armed());
    assert!(!retry.second_pass_sent());
    assert!(!retry.take_due(t0));
    assert!(!retry.take_due(t0 + Duration::from_secs(1)));

    let armed_at = t0 + Duration::from_millis(10);
    retry.arm(armed_at);
    assert!(retry.is_armed());
    assert!(!retry.second_pass_sent());

    assert!(!retry.take_due(t0));
    assert!(!retry.take_due(armed_at));
    assert!(!retry.take_due(armed_at + Duration::from_millis(50)));
    assert!(!retry.take_due(armed_at + Duration::from_millis(149)));
    assert!(!retry.second_pass_sent());

    assert!(retry.take_due(armed_at + Duration::from_millis(150)));
    assert!(retry.second_pass_sent());

    assert!(!retry.take_due(armed_at + Duration::from_millis(150)));
    assert!(!retry.take_due(armed_at + Duration::from_millis(300)));
    retry.arm(armed_at + Duration::from_millis(500));
    assert!(retry.second_pass_sent());
    assert!(!retry.take_due(armed_at + Duration::from_secs(5)));
}

#[test]
fn favorites_0x00a9_primary_and_0x00b6_legacy_disk_name_and_lvds_blank_cmd() {
    assert_eq!(VIP_MSG_FAVORITES_BTN, 0x00a9);
    assert_eq!(VIP_MSG_FAVORITES_BTN_LEGACY, 0x00b6);
    assert_eq!(LVDS_BACKLIGHT_BLANK_CMD, encode_lvds_brightness_cmd(0));

    let mut link = VipMenuLink::new();
    let mut out = Vec::new();
    let f_fav_press = encode_vip_frame(0x00a9, &[1]);
    link.on_rx_frame(&f_fav_press, false, &mut out);
    link.on_rx_frame(&f_fav_press, false, &mut out);
    assert_eq!(out, vec![MenuInput::Favorite]);
    out.clear();
    link.on_rx_frame(&encode_vip_frame(0x00a9, &[0]), false, &mut out);
    link.on_rx_frame(&f_fav_press, false, &mut out);
    assert_eq!(out, vec![MenuInput::Favorite]);
    out.clear();
    link.on_rx_frame(&encode_vip_frame(0x00b6, &[1]), false, &mut out);
    assert_eq!(out, vec![MenuInput::Favorite]);
    out.clear();
    link.on_rx_frame(&encode_vip_frame(0x00a5, &[1]), false, &mut out);
    assert!(out.is_empty());

    assert_eq!(
        block_disk_name_from_dev_path(Path::new("/dev/sda1")).as_deref(),
        Some("sda")
    );
    assert_eq!(
        block_disk_name_from_dev_path(Path::new("/dev/sdb")).as_deref(),
        Some("sdb")
    );
    assert_eq!(
        block_disk_name_from_dev_path(Path::new("/dev/mmcblk0p3")),
        None
    );
}

#[test]
fn vip_blind_poll_pacing_and_reverse_suppression_reporting_work() {
    assert_eq!(vip_blind_poll_inter_frame_delay(true), None);
    assert_eq!(
        vip_blind_poll_inter_frame_delay(false),
        Some(Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS))
    );

    let mut st = MenuState::new_main("v1.0.0", Some("Greenlight"), None, true, true);
    st.is_first_time_install = true;
    st.cancel_exits_to_stock = true;
    st.set_usb_bundles(vec![sample_usb_bundle(
        "/mnt/usb",
        "greenlight",
        "Greenlight",
        "2.0.0",
    )]);
    st.apply_initial_screen(InitialScreen::ConfirmInstall);

    let (act_tick, sup_tick) = st.handle_input_with_reverse_guard_report(MenuInput::Tick1s, true);
    assert_eq!(act_tick, MenuAction::None);
    assert_eq!(sup_tick, None);

    let (act_rev, sup_rev) = st.handle_input_with_reverse_guard_report(MenuInput::OkPress, true);
    assert_eq!(act_rev, MenuAction::None);
    assert_eq!(sup_rev, Some(MenuAction::BootStock));
    assert_eq!(sup_rev.unwrap().log_label(), "boot-stock");

    let (act_ok, sup_ok) = st.handle_input_with_reverse_guard_report(MenuInput::OkPress, false);
    assert_eq!(act_ok, MenuAction::BootStock);
    assert_eq!(act_ok.log_label(), "boot-stock");
    assert_eq!(sup_ok, None);
}

#[test]
fn build_usb_bundle_info_from_report_carries_inline_install_tips_and_bundle_path() {
    let mzd_path = PathBuf::from("/mnt/usb/greenlight-2.0.0.mzd");
    let rep = mzd_boot_kexec::kexec::VerifiedBundleReport {
        schema: 2,
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("2.0.0".to_string()),
        display_name: "Greenlight 2.0.0".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        kexec_module_path: None,
        kexec_module_bytes: None,
        kexec_module_sha256: None,
        kernel_path: PathBuf::from("os/zImage"),
        kernel_bytes: 4096,
        kernel_sha256: "aa".repeat(32),
        dtb_path: PathBuf::from("os/board.dtb"),
        dtb_bytes: 64,
        dtb_sha256: "bb".repeat(32),
        dtb_bootargs: None,
        initramfs_path: None,
        initramfs_bytes: None,
        initramfs_sha256: None,
        initramfs_install_error: None,
        stage1_bin_path: None,
        stage1_bin_bytes: None,
        stage1_bin_sha256: None,
        stage1_version: None,
        stage2_overlay_path: None,
        stage2_overlay_bytes: None,
        stage2_overlay_sha256: None,
        slot_initramfs_path: None,
        slot_initramfs_bytes: None,
        slot_initramfs_sha256: None,
        mzd_boot_version: None,
        mzd_boot_payload_sha256: None,
        rootfs_tar_sha256: None,
        cmdline: None,
        install_tips: vec!["Tip one.".to_string(), "Tip two.".to_string()],
        max_unsettled_boots: 2,
        defer_on_reverse: true,
        escape_hatch: "hold-back".to_string(),
    };

    let info = build_usb_bundle_info_from_report(mzd_path.clone(), rep);
    assert_eq!(info.bundle_path, mzd_path);
    assert_eq!(info.id.as_deref(), Some("greenlight"));
    assert_eq!(info.install_tips, vec!["Tip one.", "Tip two."]);
}

#[test]
fn vip_menu_link_polls_and_decodes_calibrated_atod_battery_mv() {
    assert_eq!(
        decode_vip_atod_battery_mv(&741u16.to_le_bytes()),
        Some(13_796)
    );
    assert_eq!(
        decode_vip_atod_battery_mv(&643u16.to_le_bytes()),
        Some(11_996)
    );
    assert_eq!(
        decode_vip_atod_battery_mv(&580u16.to_le_bytes()),
        Some(10_839)
    );
    assert_eq!(decode_vip_atod_battery_mv(&0u16.to_le_bytes()), None);
    assert_eq!(decode_vip_atod_battery_mv(&0xffffu16.to_le_bytes()), None);
    assert_eq!(decode_vip_atod_battery_mv(&[0x01]), None);

    let mut link = VipMenuLink::new();
    link.enqueue_startup_handshake();
    let mut saw_atod_req = false;
    let mut out = Vec::new();
    for _ in 0..16 {
        let (tx, sent) = link.next_tx_frame();
        if sent && u16::from_le_bytes([tx[0], tx[1]]) == VIP_MSG_ATOD_REQUEST_1 {
            assert_eq!(tx[2], 1);
            assert_eq!(tx[3], VIP_ATOD_BATTERY_CHANNEL);
            saw_atod_req = true;
        }
        link.on_rx_frame(&VIP_FRAME_ACK, sent, &mut out);
    }
    assert!(
        saw_atod_req,
        "startup handshake must queue VIP ATOD battery poll"
    );
    assert_eq!(link.last_battery_mv, None);

    let rx_low = encode_vip_frame(VIP_MSG_ATOD_RESPONSE_1, &580u16.to_le_bytes());
    link.on_rx_frame(&rx_low, false, &mut out);
    assert_eq!(link.last_battery_mv, Some(10_839));
}

struct MockStopAndWaitVip {
    fifo: VecDeque<[u8; VIP_FRAME_LEN]>,
    awaiting_host_ack: bool,
    acks_seen: usize,
}

impl MockStopAndWaitVip {
    fn new(fifo: VecDeque<[u8; VIP_FRAME_LEN]>) -> Self {
        Self {
            fifo,
            awaiting_host_ack: false,
            acks_seen: 0,
        }
    }

    fn xfer(&mut self, tx: &[u8; VIP_FRAME_LEN], rx: &mut [u8; VIP_FRAME_LEN]) -> bool {
        if *tx == VIP_FRAME_ACK {
            self.acks_seen += 1;
            if self.awaiting_host_ack {
                let _ = self.fifo.pop_front();
                self.awaiting_host_ack = false;
            }
            *rx = VIP_FRAME_IDLE;
        } else if !self.awaiting_host_ack {
            if let Some(&front) = self.fifo.front() {
                *rx = front;
                self.awaiting_host_ack = true;
            } else {
                *rx = VIP_FRAME_IDLE;
            }
        } else {
            *rx = VIP_FRAME_IDLE;
        }
        true
    }
}

#[test]
fn pump_vip_burst_drains_20_frame_can_flood_and_commander_rotate_with_immediate_acks() {
    let can_ids: [u16; 20] = [
        0x0100, 0x0107, 0x0118, 0x0119, 0x011a, 0x011b, 0x0123, 0x015b, 0x0100, 0x0107, 0x0119,
        0x011a, 0x011b, 0x0123, 0x015b, 0x0100, 0x0107, 0x0119, 0x011b, 0x0123,
    ];
    let mut fifo: VecDeque<[u8; VIP_FRAME_LEN]> = can_ids
        .iter()
        .enumerate()
        .map(|(i, &id)| encode_vip_frame(id, &[0x01, i as u8, 0x00, 0x00]))
        .collect();
    fifo.push_back(encode_vip_frame(0x0086, &[1]));

    let mut mock = MockStopAndWaitVip::new(fifo);
    let mut link = VipMenuLink::new();
    let mut out = Vec::new();
    let mut sleeps = Vec::new();
    let stats = pump_vip_burst(
        &mut link,
        &mut out,
        VIP_PUMP_MAX_BURST,
        false,
        |tx, rx, _cs| mock.xfer(tx, rx),
        || false,
        |d| sleeps.push(d),
    );
    assert!(mock.fifo.is_empty());
    assert_eq!(out, vec![MenuInput::RotateCw]);
    assert_eq!(mock.acks_seen, 21);
    assert!(!link.has_pending_tx());
    assert_eq!(stats.non_idle_rx, 21);
    assert_eq!(stats.transfers, 43);
    assert!(!stats.hit_burst_cap);
    assert!(stats.is_busy());
    assert_eq!(sleeps.len(), 42);
    assert!(sleeps
        .iter()
        .all(|&d| d == Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS)));

    // Idle follow-up poll exits in 1 transfer with 0 sleeps and `is_busy() == false`.
    let mut idle_sleeps = 0usize;
    let idle_stats = pump_vip_burst(
        &mut link,
        &mut out,
        VIP_PUMP_MAX_BURST,
        false,
        |_tx, rx, _cs| {
            *rx = VIP_FRAME_IDLE;
            true
        },
        || false,
        |_| idle_sleeps += 1,
    );
    assert_eq!(idle_stats.transfers, 1);
    assert_eq!(idle_stats.non_idle_rx, 0);
    assert!(!idle_stats.is_busy());
    assert_eq!(idle_sleeps, 0);
}

#[test]
fn pump_vip_burst_handles_hw_irq_cap_flush_and_noisy_bus() {
    let mut link = VipMenuLink::new();
    let mut out = Vec::new();

    // Hardware `VIP_IRQ` active drains multi-frame bursts with 0 blind-poll sleeps.
    let irq_fifo: VecDeque<[u8; VIP_FRAME_LEN]> = VecDeque::from([
        encode_vip_frame(0x0100, &[0x01, 0x02, 0x03, 0x04]),
        encode_vip_frame(0x0087, &[1]),
    ]);
    let irq_low = std::cell::Cell::new(!irq_fifo.is_empty());
    let mut irq_mock = MockStopAndWaitVip::new(irq_fifo);
    let mut irq_sleeps = 0usize;
    let irq_stats = pump_vip_burst(
        &mut link,
        &mut out,
        VIP_PUMP_MAX_BURST,
        true,
        |tx, rx, _cs| {
            let ok = irq_mock.xfer(tx, rx);
            irq_low.set(!irq_mock.fifo.is_empty());
            ok
        },
        || irq_low.get(),
        |_| irq_sleeps += 1,
    );
    assert_eq!(out, vec![MenuInput::RotateCcw]);
    assert_eq!(irq_sleeps, 0);
    assert_eq!(irq_stats.non_idle_rx, 2);
    assert_eq!(irq_stats.transfers, 4);
    assert!(!link.has_pending_tx());

    // Heavy 30-frame flood exceeding `VIP_PUMP_MAX_BURST` flushes the final ACK.
    let heavy_fifo: VecDeque<[u8; VIP_FRAME_LEN]> = (0..30u8)
        .map(|i| encode_vip_frame(0x0100, &[i, 0, 0, 0]))
        .collect();
    let mut heavy_mock = MockStopAndWaitVip::new(heavy_fifo);
    let mut heavy_link = VipMenuLink::new();
    let heavy_stats = pump_vip_burst(
        &mut heavy_link,
        &mut out,
        VIP_PUMP_MAX_BURST,
        false,
        |tx, rx, _cs| heavy_mock.xfer(tx, rx),
        || false,
        |_| {},
    );
    assert!(heavy_stats.hit_burst_cap);
    assert!(heavy_stats.is_busy());
    assert_eq!(heavy_link.tx_ctrl_kind(), 0);
    assert!(!heavy_mock.awaiting_host_ack);

    // Noisy / disconnected 0xFF SPI bus is bounded to 4 transfers.
    let mut noisy_link = VipMenuLink::new();
    let noisy_stats = pump_vip_burst(
        &mut noisy_link,
        &mut out,
        VIP_PUMP_MAX_BURST,
        false,
        |_tx, rx, _cs| {
            *rx = [0xff; VIP_FRAME_LEN];
            true
        },
        || false,
        |_| {},
    );
    assert_eq!(noisy_stats.transfers, 4);
}

#[test]
fn stock_74_00_324a_day_night_curves_and_dimmer_sweep() {
    assert_eq!(LVDS_BRIGHTNESS_WAKE_SAFE, 7_440);
    assert_eq!(compute_lvds_brightness_level(false, 28), 5_000);
    assert_eq!(compute_lvds_brightness_level(false, 100), 9_800);
    assert_eq!(compute_lvds_brightness_level(true, 28), 10);
    assert_eq!(compute_lvds_brightness_level(true, 64), 150);
    assert_eq!(compute_lvds_brightness_level(true, 100), 1_500);

    // Live night dimmer sweep across real-car HEC steps (28..=100) is monotonic within 10..=1500.
    let mut prev_night = 0u16;
    let mut prev_day = 0u16;
    for pct in [28u8, 40, 50, 64, 75, 84, 92, 100] {
        let n = compute_lvds_brightness_level(true, pct);
        let d = compute_lvds_brightness_level(false, pct);
        assert!(n >= prev_night && (10..=1_500).contains(&n));
        assert!(d >= prev_day && (5_000..=9_800).contains(&d));
        prev_night = n;
        prev_day = d;
    }

    // Re-entering menu with LVDS already awake must track actual panel PWM (never silently
    // swallowing illumination changes that arrived during open() or across Progress handoff).
    assert_eq!(initial_last_sent_brightness(true, 150, Some(7_440)), 150);
    assert_eq!(initial_last_sent_brightness(false, 574, Some(150)), 150);
    assert_ne!(initial_last_sent_brightness(false, 574, Some(150)), 574);
    assert_eq!(initial_last_sent_brightness(false, 150, None), u16::MAX);
}

#[test]
fn vip_0x00e0_active_high_day_polarity_and_zero_0x0118_oscillation() {
    let mut link = VipMenuLink::new();
    let mut out = Vec::new();

    // 1-byte Day 0x00e0 before 0x0118 defaults dimmer to midpoint (64 -> 7_055 on Stock Day curve).
    let expected_day_mid = compute_lvds_brightness_level(false, HEC_DIMMER_DEFAULT_PCT);
    let f_day_00e0 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x01]);
    assert!(link.on_rx_frame(&f_day_00e0, false, &mut out));
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(expected_day_mid),
        "0x00e0 [0x01] MUST decode as daytime Stock curve"
    );

    // Once 0x0118 reports headlights=1, dimmer=28% while 0x00e0 stays Day, Day mode wins at
    // DP0 (5_000) and alternating 0x0118 + 0x00e0 produces ZERO UART brightness oscillation!
    let f_hec_hl_on = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 28, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_hec_hl_on, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_DAY_MIN)
    );
    assert_eq!(link.illumination.last_dimmer_pct, Some(28));
    let mut last_sent = LVDS_BRIGHTNESS_DAY_MIN;
    let mut uart_writes = 0usize;
    for _ in 0..8 {
        link.on_rx_frame(&f_day_00e0, false, &mut out);
        if link.illumination.desired_lvds_brightness.unwrap() != last_sent {
            uart_writes += 1;
            last_sent = link.illumination.desired_lvds_brightness.unwrap();
        }
        link.on_rx_frame(&f_hec_hl_on, false, &mut out);
        if link.illumination.desired_lvds_brightness.unwrap() != last_sent {
            uart_writes += 1;
            last_sent = link.illumination.desired_lvds_brightness.unwrap();
        }
    }
    assert_eq!(uart_writes, 0);

    // Switching 0x00e0 to Night [0x00] drops immediately to Stock Night curve (28% -> NM5 = 10)
    // with zero oscillation across alternating 0x0118 + 0x00e0 frames.
    let f_night_00e0 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00]);
    link.on_rx_frame(&f_night_00e0, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_MIN)
    );
    for _ in 0..8 {
        link.on_rx_frame(&f_hec_hl_on, false, &mut out);
        assert_eq!(
            link.illumination.desired_lvds_brightness,
            Some(LVDS_BRIGHTNESS_NIGHT_MIN)
        );
        link.on_rx_frame(&f_night_00e0, false, &mut out);
        assert_eq!(
            link.illumination.desired_lvds_brightness,
            Some(LVDS_BRIGHTNESS_NIGHT_MIN)
        );
    }

    // Live night dimmer adjustment (28 -> 64 -> 84) updates accurately without deadband loss.
    let f_night_64 = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 64, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_night_64, false, &mut out);
    assert_eq!(
        link.illumination.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_DEFAULT)
    );

    let f_night_84 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00, 84]);
    link.on_rx_frame(&f_night_84, false, &mut out);
    let expected_84 = compute_lvds_brightness_level(true, 84);
    assert_eq!(link.illumination.last_dimmer_pct, Some(84));
    assert_eq!(link.illumination.desired_lvds_brightness, Some(expected_84));
    let f_hec_84 = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 84, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_hec_84, false, &mut out);
    assert_eq!(link.illumination.desired_lvds_brightness, Some(expected_84));
}

#[cfg(unix)]
#[test]
fn vip_irq_pin_cached_pread_handles_missing_active_low_and_aliases() {
    let base = std::env::temp_dir().join(format!(
        "mzd-boot-vip-irq-pin-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let missing = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
    assert!(!missing.is_open());
    assert!(!missing.is_asserted());

    let g42 = base.join("gpio42");
    std::fs::create_dir_all(&g42).unwrap();
    std::fs::write(g42.join("direction"), "out\n").unwrap();
    std::fs::write(g42.join("active_low"), "0\n").unwrap();
    std::fs::write(g42.join("value"), "1\n").unwrap();
    let pin = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
    assert!(pin.is_open());
    assert_eq!(
        std::fs::read_to_string(g42.join("direction")).unwrap(),
        "in\n"
    );
    assert!(!pin.is_asserted());
    std::fs::write(g42.join("value"), "0\n").unwrap();
    assert!(pin.is_asserted());
    std::fs::write(g42.join("value"), "1\n").unwrap();
    assert!(!pin.is_asserted());

    let alias = base.join("VIP Interrupt");
    std::fs::create_dir_all(&alias).unwrap();
    std::fs::write(alias.join("active_low"), "1\n").unwrap();
    std::fs::write(alias.join("value"), "1\n").unwrap();
    let alias_pin = VipIrqPin::open_at(&base, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
    assert!(alias_pin.is_open());
    assert!(alias_pin.is_asserted());
    std::fs::write(alias.join("value"), "0\n").unwrap();
    assert!(!alias_pin.is_asserted());

    let sym_root = base.join("sym-root");
    let sym_dir = sym_root.join("gpio42");
    std::fs::create_dir_all(&sym_dir).unwrap();
    let target = sym_root.join("real_val");
    std::fs::write(&target, "0\n").unwrap();
    std::os::unix::fs::symlink(&target, sym_dir.join("value")).unwrap();
    let sym_pin = VipIrqPin::open_at(&sym_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
    assert!(!sym_pin.is_open());
    assert!(!sym_pin.is_asserted());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn non_blocking_job_try_take_never_stalls_and_cooperatively_cancels() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let gate = Arc::new(AtomicBool::new(false));
    let gate_worker = Arc::clone(&gate);
    let mut job = NonBlockingJob::spawn("test-nb-ok", move |_cancel| {
        while !gate_worker.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        42u32
    })
    .expect("spawn ok");
    let t0 = Instant::now();
    assert!(job.try_take().is_none());
    assert!(t0.elapsed() < Duration::from_millis(50));
    gate.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(2);
    let got = loop {
        if let Some(res) = job.try_take() {
            break res;
        }
        assert!(Instant::now() < deadline, "worker did not finish in time");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(got.unwrap(), 42);

    let cancel_job = NonBlockingJob::spawn("test-nb-cancel", move |cancel| {
        let mut ticks = 0u32;
        while !cancel.load(Ordering::Relaxed) {
            ticks += 1;
            std::thread::sleep(Duration::from_millis(2));
            if ticks > 2000 {
                return false;
            }
        }
        true
    })
    .expect("spawn cancel");
    let mut keepalives = 0u32;
    let saw_cancel = cancel_job
        .join_with_keepalive(true, Duration::from_millis(5), || {
            keepalives += 1;
        })
        .expect("join ok");
    assert!(saw_cancel);
    assert!(keepalives >= 1);
}

#[test]
fn lvds_sleep_cmd_checksum_matches_contract() {
    let sleep_sum: u8 = LVDS_SLEEP_MODE_CMD[..10]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    assert_eq!(sleep_sum, LVDS_SLEEP_MODE_CMD[10]);
    assert_eq!(LVDS_SLEEP_MODE_CMD[10], 0x87);
}
