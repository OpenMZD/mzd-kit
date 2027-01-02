// SPDX-License-Identifier: GPL-3.0-or-later
//! VIP SPI protocol, LVDS GPIO/wake, headless prompt, bundle staging, and non-blocking job tests.

use super::super::*;
use super::sample_usb_bundle;
use crate::state::ScratchMedia;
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

    // Verify early-boot probe handshake emits 0x0002 -> 0x0160 -> 0x0030 via stop-and-wait
    // (Transfer N: TX data / RX IDLE; Transfer N+1: TX IDLE / RX ACK) before Back RX.
    let mut probe_link = VipMenuLink::new();
    probe_link.enqueue_early_probe_handshake();
    for expected_id in [VIP_MSG_SYS_HELLO, VIP_MSG_SPI_COMM_READY, VIP_MSG_HB_RESP] {
        let (tx, sd) = probe_link.next_tx_frame();
        assert!(sd, "expected data TX for 0x{expected_id:04x}");
        assert_eq!(u16::from_le_bytes([tx[0], tx[1]]), expected_id);
        probe_link.on_rx_frame(&VIP_FRAME_IDLE, sd, &mut out);
        let (tx_ack_poll, sd_poll) = probe_link.next_tx_frame();
        assert!(!sd_poll);
        assert_eq!(tx_ack_poll, VIP_FRAME_IDLE);
        probe_link.on_rx_frame(&VIP_FRAME_ACK, sd_poll, &mut out);
    }
    assert!(!probe_link.back_pressed_seen);
    let f_back_fresh = encode_vip_frame(0x00b3, &[1]);
    probe_link.on_rx_frame(&f_back_fresh, false, &mut out);
    assert!(probe_link.back_pressed_seen);
    out.clear();

    // Rotary CW 2 steps
    let f_cw = encode_vip_frame(0x0086, &[2]);
    link.on_rx_frame(&f_cw, false, &mut out);
    assert_eq!(out, vec![MenuInput::RotateCw, MenuInput::RotateCw]);
    out.clear();

    // Back press + hold deduplication + release
    let f_back = encode_vip_frame(0x00b3, &[1]);
    link.on_rx_frame(&f_back, false, &mut out);
    link.on_rx_frame(&f_back, false, &mut out);
    assert_eq!(out, vec![MenuInput::Back]);
    assert!(link.back_pressed_seen);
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
    assert_eq!(link.desired_lvds_brightness, None);
    let f_day = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 0, 100, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_day, false, &mut out);
    assert_eq!(link.desired_lvds_brightness, Some(LVDS_BRIGHTNESS_DAY));
    let f_night_mid = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 64, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_night_mid, false, &mut out);
    assert_eq!(
        link.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_DEFAULT),
        "night midpoint dimmer (64%) must hit exact Stock 74.00.324A NP0 (150)"
    );
    let f_night_max = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 100, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_night_max, false, &mut out);
    assert_eq!(
        link.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_MAX),
        "night max dimmer (100%) must hit exact Stock 74.00.324A NP5 (1500)"
    );
    let f_cancel = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 28, 1, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_cancel, false, &mut out);
    assert_eq!(
        link.desired_lvds_brightness,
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
fn stage_usb_stock_toob_fallback_validates_magic_size_and_rejects_symlinks() {
    let base = std::env::temp_dir().join(format!("mzd-menu-stock-toob-fb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let usb = base.join("usb");
    let rec = usb.join("MZD_RECOVERY");
    std::fs::create_dir_all(&rec).unwrap();
    let dst = base.join("run/ffx00-stock.bin");

    // Missing file -> None
    assert!(stage_usb_stock_toob_fallback(&usb, &dst).is_none());

    // Bad magic -> None
    let mut bad = vec![0u8; 512];
    bad[..4].copy_from_slice(b"NOPE");
    std::fs::write(rec.join("stock-ffx00.bin"), &bad).unwrap();
    assert!(stage_usb_stock_toob_fallback(&usb, &dst).is_none());
    assert!(!dst.exists());

    // Valid TOOB header -> copied cleanly
    let mut good = vec![0x55u8; 1024];
    good[..4].copy_from_slice(b"TOOB");
    std::fs::write(rec.join("stock-ffx00.bin"), &good).unwrap();
    let staged = stage_usb_stock_toob_fallback(&usb, &dst).expect("valid TOOB staged");
    assert_eq!(staged, dst);
    assert_eq!(std::fs::read(&dst).unwrap(), good);

    // Symlinked source rejected fail-closed
    #[cfg(unix)]
    {
        let real = base.join("outside.bin");
        std::fs::write(&real, &good).unwrap();
        let _ = std::fs::remove_file(rec.join("stock-ffx00.bin"));
        std::os::unix::fs::symlink(&real, rec.join("stock-ffx00.bin")).unwrap();
        let dst2 = base.join("run/ffx00-stock-2.bin");
        assert!(stage_usb_stock_toob_fallback(&usb, &dst2).is_none());
        assert!(!dst2.exists());
    }

    let _ = std::fs::remove_dir_all(&base);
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
fn favorites_0x00a9_primary_and_0x00b6_legacy_sd_sniffing_and_lvds_blank_cmd() {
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
        classify_removable_scratch_kind("Generic", "Ultra HS-COMBO"),
        ScratchMedia::SdCard
    );

    let mut exfat = [0u8; 512];
    exfat[3..11].copy_from_slice(b"EXFAT   ");
    assert_eq!(
        sniff_unsupported_fs_magic(&exfat),
        Some(UnsupportedFsKind::Exfat)
    );
    let mut ntfs = [0u8; 512];
    ntfs[3..11].copy_from_slice(b"NTFS    ");
    assert_eq!(
        sniff_unsupported_fs_magic(&ntfs),
        Some(UnsupportedFsKind::Ntfs)
    );
    assert_eq!(
        sniff_unsupported_fs_magic(&[0u8; 512]),
        Some(UnsupportedFsKind::Unformatted)
    );
    let mut fat32 = [0u8; 512];
    fat32[3..11].copy_from_slice(b"MSDOS5.0");
    fat32[510] = 0x55;
    fat32[511] = 0xAA;
    assert_eq!(sniff_unsupported_fs_magic(&fat32), None);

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
fn run_with_keepalive_pumps_repeatedly_during_slow_work_and_surfaces_panics() {
    let mut ticks = 0usize;
    let out = run_with_keepalive(
        Duration::from_millis(15),
        || {
            std::thread::sleep(Duration::from_millis(120));
            42u32
        },
        || {
            ticks += 1;
        },
    )
    .expect("worker result returned cleanly");
    assert_eq!(out, 42);
    assert!(
        ticks >= 3,
        "expected >= 3 keepalive ticks during 120 ms slow work, got {ticks}"
    );

    let mut panic_ticks = 0usize;
    let err = run_with_keepalive(
        Duration::from_millis(10),
        || -> u32 {
            panic!("simulated worker failure");
        },
        || {
            panic_ticks += 1;
        },
    )
    .expect_err("panicking worker must fail loudly");
    assert!(panic_ticks >= 1);
    assert!(
        err.contains("panicked"),
        "expected panic diagnostic, got: {err}"
    );
}

#[test]
fn keepalive_fires_continuously_during_slow_simulated_usb_verify() {
    let tmp = std::env::temp_dir().join(format!(
        "mzd-boot-keepalive-usb-verify-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let boot_dir = tmp.join("boot");
    std::fs::create_dir_all(&boot_dir).unwrap();

    let mut z = vec![0x5Au8; 4096];
    z[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    let zlen = z.len() as u32;
    z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());

    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
    dtb[12..16].copy_from_slice(&64u32.to_be_bytes());
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes());
    dtb[36..40].copy_from_slice(&24u32.to_be_bytes());
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes());

    let k_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&z);
    let d_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&dtb);
    let manifest = format!(
        "schema = 2\nname = \"Slow Stick OS\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         [safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
    );
    let mzd_path = tmp.join("slow-stick-os.mzd");
    write_stored_test_zip(
        &mzd_path,
        &[
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
        ],
    );

    let verify_path = mzd_path.clone();
    let mut ticks = 0usize;
    let rep = run_with_keepalive(
        Duration::from_millis(15),
        move || {
            std::thread::sleep(Duration::from_millis(120));
            mzd_boot_kexec::kexec::verify_mzd_bundle(&verify_path).map_err(|e| e.to_string())
        },
        || {
            ticks += 1;
        },
    )
    .expect("keepalive worker must succeed")
    .expect("real OS bundle must verify cleanly");

    assert!(
        ticks >= 4,
        "keepalive must pump continuously during slow USB verify (got {ticks} ticks)"
    );
    assert_eq!(rep.name, "Slow Stick OS");
    assert_eq!(rep.kernel_sha256.to_string(), k_sha.to_string());

    let _ = std::fs::remove_dir_all(&tmp);
}

fn assert_lvds_pwrdwn_export_and_reuse(tmp: &Path) {
    let stock_root = tmp.join("stock-3035");
    std::fs::create_dir_all(&stock_root).unwrap();
    let export_file = stock_root.join("export");
    std::fs::write(&export_file, "").unwrap();
    let mut export_hook_calls = 0usize;

    let created = set_sysfs_gpio_output_at(
        &stock_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        false,
        || {
            export_hook_calls += 1;
            assert_eq!(std::fs::read_to_string(&export_file).unwrap(), "148\n");
            let alias_dir = stock_root.join("LVDS Powerdown");
            std::fs::create_dir_all(&alias_dir).unwrap();
            std::fs::write(alias_dir.join("direction"), "in\n").unwrap();
            std::fs::write(alias_dir.join("value"), "1\n").unwrap();
        },
    )
    .expect("Stock 3.0.35 post-export 'LVDS Powerdown' alias must resolve");

    assert_eq!(export_hook_calls, 1);
    assert_eq!(created, stock_root.join("LVDS Powerdown"));
    assert_eq!(
        std::fs::read_to_string(created.join("direction")).unwrap(),
        "low\n"
    );
    assert_eq!(
        std::fs::read_to_string(created.join("value")).unwrap(),
        "0\n"
    );

    std::fs::write(&export_file, "UNTOUCHED\n").unwrap();
    let reused = set_sysfs_gpio_output_at(
        &stock_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        true,
        || panic!("must not invoke export hook when alias already exists"),
    )
    .expect("already-exported 'LVDS Powerdown' must reuse cleanly");
    assert_eq!(reused, stock_root.join("LVDS Powerdown"));
    assert_eq!(
        std::fs::read_to_string(&export_file).unwrap(),
        "UNTOUCHED\n"
    );
    assert_eq!(
        std::fs::read_to_string(reused.join("direction")).unwrap(),
        "high\n"
    );
    assert_eq!(
        std::fs::read_to_string(reused.join("value")).unwrap(),
        "1\n"
    );
}

#[test]
fn sysfs_lvds_pwrdwn_resolves_stock_space_alias_after_export_and_fails_loudly() {
    assert_eq!(LVDS_PWRDWN_GPIO, 148);
    assert_eq!(
        LVDS_PWRDWN_ALIASES,
        ["LVDS Powerdown", "DO_LVDS_PWRDWN", "gpio148"]
    );
    assert_eq!(LVDS_GMSL_SETTLE_MS, 100);

    let tmp = std::env::temp_dir().join(format!("mzd-boot-lvds-gpio-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    assert_lvds_pwrdwn_export_and_reuse(&tmp);

    // Pre-exported `DO_LVDS_PWRDWN` with `direction_may_change=0` (only `value` exists)
    let fixed_dir_root = tmp.join("fixed-direction");
    let fixed_alias = fixed_dir_root.join("DO_LVDS_PWRDWN");
    std::fs::create_dir_all(&fixed_alias).unwrap();
    std::fs::write(fixed_alias.join("value"), "0\n").unwrap();
    let fixed_res = set_sysfs_gpio_output_at(
        &fixed_dir_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        true,
        || panic!("must not export pre-exported DO_LVDS_PWRDWN"),
    )
    .expect("direction_may_change=0 value-only GPIO must succeed");
    assert_eq!(fixed_res, fixed_alias);
    assert!(!fixed_alias.join("direction").exists());
    assert_eq!(
        std::fs::read_to_string(fixed_alias.join("value")).unwrap(),
        "1\n"
    );

    // Generic Linux kernel creating numeric `gpio148` after export resolves cleanly too.
    let numeric_root = tmp.join("numeric-linux7");
    std::fs::create_dir_all(&numeric_root).unwrap();
    std::fs::write(numeric_root.join("export"), "").unwrap();
    let num_res = set_sysfs_gpio_output_at(
        &numeric_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        true,
        || {
            let d = numeric_root.join("gpio148");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("direction"), "in\n").unwrap();
            std::fs::write(d.join("value"), "0\n").unwrap();
        },
    )
    .expect("numeric gpio148 fallback must resolve");
    assert_eq!(num_res, numeric_root.join("gpio148"));
    assert_eq!(
        std::fs::read_to_string(num_res.join("value")).unwrap(),
        "1\n"
    );

    // Missing `export` OR export succeeding without creating any matching alias fails loudly.
    let missing_export_root = tmp.join("missing-export");
    std::fs::create_dir_all(&missing_export_root).unwrap();
    let err_no_export = set_sysfs_gpio_output_at(
        &missing_export_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        false,
        || panic!("export failed so on_after_export must not run"),
    )
    .expect_err("missing export must fail loudly");
    assert!(err_no_export.contains("sysfs gpio 148"), "{err_no_export}");
    assert!(
        err_no_export.contains("export write failed"),
        "{err_no_export}"
    );

    let silent_export_root = tmp.join("silent-export");
    std::fs::create_dir_all(&silent_export_root).unwrap();
    std::fs::write(silent_export_root.join("export"), "").unwrap();
    let err_no_dir = set_sysfs_gpio_output_at(
        &silent_export_root,
        LVDS_PWRDWN_GPIO,
        &LVDS_PWRDWN_ALIASES,
        false,
        || {},
    )
    .expect_err("export without matching dir must fail loudly");
    assert!(err_no_dir.contains("LVDS Powerdown"), "{err_no_dir}");
    assert!(
        err_no_dir.contains("no matching GPIO dir appeared"),
        "{err_no_dir}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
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

fn write_stored_test_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut buf = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let nb = name.as_bytes();
        let crc = crc32fast::hash(data);
        let len = data.len() as u32;
        let lho = buf.len() as u32;
        buf.extend_from_slice(b"PK\x03\x04");
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(data);

        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&(0o100_644u32 << 16).to_le_bytes());
        cd.extend_from_slice(&lho.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_start = buf.len() as u32;
    let cd_size = cd.len() as u32;
    buf.extend_from_slice(&cd);
    buf.extend_from_slice(b"PK\x05\x06");
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_start.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(out, &buf).unwrap();
}

#[test]
fn build_usb_bundle_info_from_report_carries_inline_install_tips_and_bundle_path() {
    let tmp =
        std::env::temp_dir().join(format!("mzd-boot-inline-tips-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let mut z = vec![0x5Au8; 4096];
    let zlen = z.len() as u32;
    z[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());

    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
    dtb[12..16].copy_from_slice(&64u32.to_be_bytes());
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
    dtb[36..40].copy_from_slice(&24u32.to_be_bytes());
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes());

    let k_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&z);
    let d_sha = mzd_boot_kexec::sha256::Sha256::hash_bytes(&dtb);
    let manifest = format!(
        "schema = 2\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         install_tips = [\"Tip one.\", \"Tip two.\"]\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    let mzd_path = tmp.join("greenlight-2.0.0.mzd");
    write_stored_test_zip(
        &mzd_path,
        &[
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
        ],
    );

    let rep = mzd_boot_kexec::kexec::verify_mzd_bundle(&mzd_path).expect("verify .mzd");
    let info = build_usb_bundle_info_from_report(mzd_path.clone(), rep);
    assert_eq!(info.bundle_path, mzd_path);
    assert_eq!(info.id.as_deref(), Some("greenlight"));
    assert_eq!(info.install_tips, vec!["Tip one.", "Tip two."]);

    let _ = std::fs::remove_dir_all(&tmp);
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
        link.desired_lvds_brightness,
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
    assert_eq!(link.desired_lvds_brightness, Some(LVDS_BRIGHTNESS_DAY_MIN));
    assert_eq!(link.last_dimmer_pct, 28);
    let mut last_sent = LVDS_BRIGHTNESS_DAY_MIN;
    let mut uart_writes = 0usize;
    for _ in 0..8 {
        link.on_rx_frame(&f_day_00e0, false, &mut out);
        if link.desired_lvds_brightness.unwrap() != last_sent {
            uart_writes += 1;
            last_sent = link.desired_lvds_brightness.unwrap();
        }
        link.on_rx_frame(&f_hec_hl_on, false, &mut out);
        if link.desired_lvds_brightness.unwrap() != last_sent {
            uart_writes += 1;
            last_sent = link.desired_lvds_brightness.unwrap();
        }
    }
    assert_eq!(uart_writes, 0);

    // Switching 0x00e0 to Night [0x00] drops immediately to Stock Night curve (28% -> NM5 = 10)
    // with zero oscillation across alternating 0x0118 + 0x00e0 frames.
    let f_night_00e0 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00]);
    link.on_rx_frame(&f_night_00e0, false, &mut out);
    assert_eq!(
        link.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_MIN)
    );
    for _ in 0..8 {
        link.on_rx_frame(&f_hec_hl_on, false, &mut out);
        assert_eq!(
            link.desired_lvds_brightness,
            Some(LVDS_BRIGHTNESS_NIGHT_MIN)
        );
        link.on_rx_frame(&f_night_00e0, false, &mut out);
        assert_eq!(
            link.desired_lvds_brightness,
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
        link.desired_lvds_brightness,
        Some(LVDS_BRIGHTNESS_NIGHT_DEFAULT)
    );

    let f_night_84 = encode_vip_frame(VIP_MSG_CAN_DAY_MODE, &[0x00, 84]);
    link.on_rx_frame(&f_night_84, false, &mut out);
    let expected_84 = compute_lvds_brightness_level(true, 84);
    assert_eq!(link.last_dimmer_pct, 84);
    assert_eq!(link.desired_lvds_brightness, Some(expected_84));
    let f_hec_84 = encode_vip_frame(
        VIP_MSG_HEC_ILLUMINATION_STATUS,
        &[0x1f, 0, 1, 1, 84, 0, 0, 0, 0, 0, 0],
    );
    link.on_rx_frame(&f_hec_84, false, &mut out);
    assert_eq!(link.desired_lvds_brightness, Some(expected_84));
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
fn scratch_scanner_gating_lvds_sleep_cmd_and_transition_resets() {
    assert!(!should_poll_scratch_scanner(
        true,
        &crate::state::Screen::Main { focus: 0 }
    ));
    assert!(!should_poll_scratch_scanner(
        true,
        &crate::state::Screen::MainWithUsb { focus: 0 }
    ));
    assert!(!should_poll_scratch_scanner(
        true,
        &crate::state::Screen::ConfirmInstall {
            focus: 0,
            return_to: crate::state::ReturnScreen::MainWithUsb,
        }
    ));
    assert!(!should_poll_scratch_scanner(
        true,
        &crate::state::Screen::Recovery {
            focus: 0,
            countdown_s: 12,
            paused: false,
        }
    ));
    assert!(!should_poll_scratch_scanner(
        false,
        &crate::state::Screen::ConfirmUninstall {
            focus: 0,
            return_to: crate::state::ReturnScreen::Main,
        }
    ));
    assert!(should_poll_scratch_scanner(
        true,
        &crate::state::Screen::ConfirmUninstall {
            focus: 0,
            return_to: crate::state::ReturnScreen::Main,
        }
    ));

    let sleep_sum: u8 = LVDS_SLEEP_MODE_CMD[..10]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    assert_eq!(sleep_sum, LVDS_SLEEP_MODE_CMD[10]);
    assert_eq!(LVDS_SLEEP_MODE_CMD[10], 0x87);

    let dummy_usb = sample_usb_bundle("/tmp/usb", "greenlight", "Greenlight", "2.0.0");
    assert_eq!(
        standalone_transition_title(&MenuAction::Restart, "Greenlight"),
        None
    );
    assert_eq!(
        standalone_transition_title(&MenuAction::BootStock, "Greenlight"),
        None
    );
    assert_eq!(
        standalone_transition_title(&MenuAction::BootInstalled, "Greenlight"),
        None
    );
    assert_eq!(
        standalone_transition_title(&MenuAction::TryUsb(Box::new(dummy_usb)), "Greenlight"),
        None
    );

    let confirm_uninstall = crate::state::Screen::ConfirmUninstall {
        focus: 0,
        return_to: crate::state::ReturnScreen::Main,
    };
    let main_screen = crate::state::Screen::Main { focus: 0 };
    let progress_screen = crate::state::Screen::Progress {
        kind: crate::state::ProgressKind::Uninstalling,
        step_idx: 0,
        pct_override: None,
        eta_secs_override: None,
    };
    assert!(should_reset_scratch_on_transition(
        &confirm_uninstall,
        &main_screen,
        &MenuAction::None
    ));
    assert!(!should_reset_scratch_on_transition(
        &confirm_uninstall,
        &progress_screen,
        &MenuAction::UninstallStock
    ));
    assert!(!should_reset_scratch_on_transition(
        &main_screen,
        &confirm_uninstall,
        &MenuAction::None
    ));
}
