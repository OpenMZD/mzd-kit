// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn sample_usb(name: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_path: PathBuf::from(format!("/mnt/usb/{name}.mzd")),
        id: None,
        name: name.to_string(),
        version: None,
        kernel_sha256: "00".repeat(32),
        dtb_sha256: "22".repeat(32),
        initramfs_sha256: Some("11".repeat(32)),
        two_stage: None,
        cmdline: None,
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    }
}

#[test]
fn favorites_star_toggles_default_os_on_bootable_rows_only() {
    let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    assert_eq!(st.default_os, DefaultOsChoice::Custom);
    assert!(st.focus_supports_favorite_default());

    // Focus 1 = Boot Mazda Connect -> ★ switches default to Stock and returns PersistDefaultOs
    st.handle_input(MenuInput::RotateCw);
    assert!(st.focus_supports_favorite_default());
    assert_eq!(
        st.handle_input(MenuInput::Favorite),
        MenuAction::PersistDefaultOs(DefaultOsChoice::Stock)
    );
    assert_eq!(st.default_os, DefaultOsChoice::Stock);

    // Focus 2 = Uninstall -> footer hides ★ Default and pressing ★ is a no-op
    st.handle_input(MenuInput::RotateCw);
    assert!(!st.focus_supports_favorite_default());
    assert_eq!(st.handle_input(MenuInput::Favorite), MenuAction::None);
    assert_eq!(st.default_os, DefaultOsChoice::Stock);

    // Focus 2 = Restore Factory -> extra RotateCw clamps at bottom (no wrap)
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(st.screen, Screen::Main { focus: 2 });

    // Rotate back up to Focus 0 = Boot Greenlight -> ★ switches default back to Custom
    st.handle_input(MenuInput::RotateCcw);
    st.handle_input(MenuInput::RotateCcw);
    assert_eq!(st.screen, Screen::Main { focus: 0 });
    assert_eq!(
        st.handle_input(MenuInput::Favorite),
        MenuAction::PersistDefaultOs(DefaultOsChoice::Custom)
    );
    assert_eq!(st.default_os, DefaultOsChoice::Custom);
}

#[test]
fn confirm_uninstall_gates_on_3gb_scratch_media_and_unlocks_live() {
    let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    st.handle_input(MenuInput::RotateCw); // focus 1 (Boot Mazda Connect)
    st.handle_input(MenuInput::RotateCw); // focus 2 (Restore Factory)
    st.handle_input(MenuInput::OkPress);
    assert_eq!(
        st.screen,
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main
        }
    );

    // Without 3 GB USB/SD scratch media: Uninstall is disabled & focus clamps to 0 (Cancel)!
    assert_eq!(st.row_count(), 1);
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st.screen,
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main
        }
    );

    // Plug in writable 3 GB USB drive -> unlocks live!
    st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::UsbDrive)));
    assert_eq!(st.row_count(), 2);
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st.screen,
        Screen::ConfirmUninstall {
            focus: 1,
            return_to: ReturnScreen::Main
        }
    );

    // Unplug USB before pressing OK -> immediately clamps focus back to Cancel!
    st.handle_input(MenuInput::ScratchMediaChanged(None));
    assert_eq!(
        st.screen,
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main
        }
    );

    // Plug SD card -> rotate to Uninstall -> OK triggers UninstallStock & locks inputs!
    st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::SdCard)));
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st.handle_input(MenuInput::OkPress),
        MenuAction::UninstallStock
    );
    assert!(matches!(
        st.screen,
        Screen::Progress {
            kind: ProgressKind::Uninstalling,
            ..
        }
    ));
    assert_eq!(st.handle_input(MenuInput::Back), MenuAction::None);
    assert_eq!(st.handle_input(MenuInput::Preempt), MenuAction::None);

    // Legacy Split-TOOB without mmcblk0p3 (`require_scratch_for_uninstall = false`):
    // Zero-USB uninstall stays immediately unlocked without needing a 3 GB scratch drive!
    let mut legacy = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    legacy.require_scratch_for_uninstall = false;
    legacy.handle_input(MenuInput::RotateCw); // Boot Mazda Connect
    legacy.handle_input(MenuInput::RotateCw); // Restore Factory
    legacy.handle_input(MenuInput::OkPress);
    assert_eq!(legacy.row_count(), 2);
    legacy.handle_input(MenuInput::RotateCw);
    assert_eq!(
        legacy.handle_input(MenuInput::OkPress),
        MenuAction::UninstallStock
    );
}

#[test]
fn recovery_countdown_pauses_on_rotate_and_auto_boots_stock_on_zero() {
    let mut st = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 2, true, true);
    assert_eq!(st.handle_input(MenuInput::Tick1s), MenuAction::None);
    assert_eq!(
        st.screen,
        Screen::Recovery {
            focus: 0,
            countdown_s: 1,
            paused: false
        }
    );
    assert_eq!(st.handle_input(MenuInput::Tick1s), MenuAction::BootStock);

    let mut st2 = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 3, true, true);
    st2.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st2.screen,
        Screen::Recovery {
            focus: 1,
            countdown_s: 3,
            paused: true
        }
    );
    assert_eq!(st2.handle_input(MenuInput::Tick1s), MenuAction::None);
}

#[test]
fn parked_popup_flow_and_live_usb_hotplug_preserve_uninstall() {
    let mut st = MenuState::new_main("v0.4.0", None, None, true, true);
    assert_eq!(st.installed_name, DEFAULT_INSTALLED_NAME);
    st.handle_input(MenuInput::UsbInserted(vec![sample_usb("MyOS")]));
    assert_eq!(st.screen, Screen::MainWithUsb { focus: 0 });
    assert_eq!(st.row_count(), 5);
    st.handle_input(MenuInput::UsbRemoved);
    assert_eq!(st.screen, Screen::Main { focus: 0 });

    let mut pop =
        MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), sample_usb("MyOS"), true);
    assert_eq!(pop.screen, Screen::ParkedPopup { focus: 0 });
    pop.handle_input(MenuInput::RotateCw); // Try
    assert!(matches!(
        pop.handle_input(MenuInput::OkPress),
        MenuAction::TryUsb(_)
    ));

    pop.handle_input(MenuInput::RotateCw); // Install (focus 2)
    assert_eq!(pop.handle_input(MenuInput::OkPress), MenuAction::None);
    assert_eq!(
        pop.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::ParkedPopup
        }
    );
    pop.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        pop.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
}

#[test]
fn reverse_guard_blocks_flash_and_rolls_back_progress_screen() {
    let mut st = MenuState::new_main(
        "v0.4.0",
        Some("VeryLongCustomOperatingSystemName 0.5.0-rc1"),
        Some(sample_usb("MyOS 1.0")),
        true,
        true,
    );
    assert_eq!(
        st.installed_name,
        "VeryLongCustomOperatingSystemName 0.5.0-rc1"
    );
    assert_eq!(
        format_os_label(Some("Greenlight 0.5.0"), Some("0.5.0")),
        "Greenlight 0.5.0"
    );
    assert_eq!(
        format_os_label(Some("Greenlight"), Some("0.5.0")),
        "Greenlight 0.5.0"
    );
    assert_eq!(format_os_label(None, None), "<unnamed>");
    for _ in 0..4 {
        st.handle_input(MenuInput::RotateCw);
    } // row 4 = Install
    st.handle_input(MenuInput::OkPress);
    st.handle_input(MenuInput::RotateCw); // focus 1 = Install
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb
        }
    );

    // Reverse engaged: pressing OK must NOT enter input-locked Progress and must NOT flash!
    assert_eq!(
        st.handle_input_with_reverse_guard(MenuInput::OkPress, true),
        MenuAction::None
    );
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb
        }
    );
    assert_eq!(
        st.handle_input_with_reverse_guard(MenuInput::Back, true),
        MenuAction::None
    );
    assert_eq!(st.screen, Screen::MainWithUsb { focus: 0 });
}

#[test]
fn split_os_name_version_and_inline_helpers_preserve_names_cleanly() {
    assert_eq!(
        split_os_name_version("Greenlight 0.4.0"),
        ("Greenlight", Some("0.4.0"))
    );
    assert_eq!(split_os_name_version("MyOS v1.0"), ("MyOS", Some("v1.0")));
    assert_eq!(
        split_os_name_version("Greenlight OS"),
        ("Greenlight OS", None)
    );
    assert_eq!(
        split_os_name_version("Project Vega"),
        ("Project Vega", None)
    );
    assert_eq!(split_os_name_version("<unnamed>"), ("<unnamed>", None));

    let mut st = MenuState::new_main("v0.4.0", Some("Greenlight 0.4.0"), None, true, true);
    assert_eq!(
        st.installed_name_and_version(),
        ("Greenlight", Some("0.4.0"))
    );
    assert_eq!(st.installed_base_name(), "Greenlight");

    st.installed_version = Some("0.4.0".to_string());
    assert_eq!(
        st.installed_name_and_version(),
        ("Greenlight", Some("0.4.0"))
    );

    st.installed_name = "CustomOS".to_string();
    st.installed_version = Some("beta-1".to_string());
    assert_eq!(
        st.installed_name_and_version(),
        ("CustomOS", Some("beta-1"))
    );
    assert_eq!(st.installed_base_name(), "CustomOS");
}

#[test]
fn unified_confirm_install_handles_same_different_first_time_and_hosted_modes() {
    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);

    // 1. Same bundled mzd-boot SHA-256 (case-insensitive) -> 2 rows, no mzd-boot line
    let mut usb_same = sample_usb("Greenlight");
    usb_same.version = Some("0.5.0".to_string());
    usb_same.bundled_mzd_boot_sha256 = Some(sha_a.to_ascii_uppercase());
    usb_same.bundled_mzd_boot_version = Some("0.4.0".to_string());

    let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), Some(usb_same), true, true);
    st.installed_version = Some("0.4.0".to_string());
    st.installed_mzd_boot_sha256 = Some(sha_a.clone());
    for _ in 0..4 {
        st.handle_input(MenuInput::RotateCw);
    } // row 4 = Install
    st.handle_input(MenuInput::OkPress); // -> ConfirmInstall
    assert!(!st.has_different_bundled_mzd_boot());
    assert_eq!(st.mzd_boot_transition_labels(), None);
    assert_eq!(st.row_count(), 2);
    st.handle_input(MenuInput::RotateCw); // focus 1 = Install
    assert!(matches!(
        st.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st.screen,
        Screen::Progress {
            kind: ProgressKind::Upgrading,
            ..
        }
    ));

    // 2. Different bundled mzd-boot SHA-256 -> STILL 2 rows (`Cancel` / `Install`),
    //    plus quiet informational `mzd-boot <cur> -> <new>` transition line!
    let mut usb_diff = sample_usb("MyOS");
    usb_diff.version = Some("1.0".to_string());
    usb_diff.bundled_mzd_boot_sha256 = Some(sha_b);
    usb_diff.bundled_mzd_boot_version = Some("v0.5.0".to_string());

    let mut st_diff = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(usb_diff.clone()),
        true,
        true,
    );
    st_diff.installed_version = Some("0.4.0".to_string());
    st_diff.installed_mzd_boot_sha256 = Some(sha_a.clone());
    assert!(st_diff.has_different_bundled_mzd_boot());
    assert_eq!(
        st_diff.mzd_boot_transition_labels(),
        Some(("0.4.0".to_string(), "0.5.0".to_string()))
    );

    // Same version label with different SHA-256 -> "0.4.0 -> different"
    st_diff.usb_bundles[0].bundled_mzd_boot_version = Some("0.4.0".to_string());
    assert_eq!(
        st_diff.mzd_boot_transition_labels(),
        Some(("0.4.0".to_string(), "different".to_string()))
    );
    // Omitted bundled mzd-boot version with different SHA-256 -> "0.4.0 -> bundled"
    st_diff.usb_bundles[0].bundled_mzd_boot_version = None;
    assert_eq!(
        st_diff.mzd_boot_transition_labels(),
        Some(("0.4.0".to_string(), "bundled".to_string()))
    );

    for _ in 0..4 {
        st_diff.handle_input(MenuInput::RotateCw);
    } // row 4 = Install
    st_diff.handle_input(MenuInput::OkPress);
    assert_eq!(st_diff.row_count(), 2);
    st_diff.handle_input(MenuInput::RotateCw); // focus 1 = Install
    assert!(matches!(
        st_diff.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));

    // 3. First-time install -> 2 rows (`Cancel` / `Install <Name> <Ver>`), FirstTimeInstall
    let mut st_first = MenuState::new_main("v0.4.0", None, Some(usb_diff.clone()), true, true);
    st_first.is_first_time_install = true;
    for _ in 0..4 {
        st_first.handle_input(MenuInput::RotateCw);
    } // row 4 = Install
    st_first.handle_input(MenuInput::OkPress);
    assert!(!st_first.has_different_bundled_mzd_boot());
    assert_eq!(st_first.row_count(), 2);
    st_first.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_first.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_first.screen,
        Screen::Progress {
            kind: ProgressKind::FirstTimeInstall,
            ..
        }
    ));

    // 4. Hosted ParkedPopup preserves 2-row confirm cleanly
    let mut pop = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb_diff, true);
    pop.installed_mzd_boot_sha256 = Some(sha_a);
    pop.handle_input(MenuInput::RotateCw);
    pop.handle_input(MenuInput::RotateCw);
    pop.handle_input(MenuInput::OkPress);
    assert_eq!(pop.row_count(), 2);
}

#[test]
fn initial_screen_direct_confirm_install_exit_to_caller_and_fallback() {
    assert_eq!(InitialScreen::parse("menu"), Some(InitialScreen::Menu));
    assert_eq!(
        InitialScreen::parse("confirm-install"),
        Some(InitialScreen::ConfirmInstall)
    );
    assert_eq!(
        InitialScreen::parse("confirm-restore"),
        Some(InitialScreen::ConfirmRestore)
    );
    assert_eq!(InitialScreen::parse("bogus"), None);

    // 1. Direct confirm-install on Path A (p3 installed): Cancel & Back exit BootInstalled
    let mut st_p3 = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS 1.0")),
        true,
        true,
    );
    st_p3.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st_p3.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::ExitToCaller,
        }
    );
    assert_eq!(
        st_p3.handle_input(MenuInput::Back),
        MenuAction::BootInstalled
    );
    assert_eq!(
        st_p3.handle_input(MenuInput::OkPress),
        MenuAction::BootInstalled
    );
    st_p3.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_p3.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_p3.screen,
        Screen::Progress {
            kind: ProgressKind::Installing,
            ..
        }
    ));

    // 2. Direct confirm-install first-time from Stock (!p3): Cancel & Back exit BootStock
    let mut st_stock = MenuState::new_main(
        "v0.4.0",
        None,
        Some(sample_usb("Greenlight 0.5.0")),
        true,
        false,
    );
    st_stock.is_first_time_install = true;
    st_stock.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st_stock.handle_input(MenuInput::Back),
        MenuAction::BootStock
    );
    assert_eq!(
        st_stock.handle_input(MenuInput::OkPress),
        MenuAction::BootStock
    );
    st_stock.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_stock.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_stock.screen,
        Screen::Progress {
            kind: ProgressKind::FirstTimeInstall,
            ..
        }
    ));

    // 2b. Existing Path A car (`!is_first_time_install`) launched from Stock Mazda Connect
    // (`mzd_boot.confirm_install=1` -> `cancel_exits_to_stock = true`): Cancel & Back MUST
    // return to Stock Mazda Connect (`BootStock`), NOT force-boot the installed custom OS!
    let mut st_p3_from_stock = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS 1.0")),
        true,
        true,
    );
    st_p3_from_stock.is_first_time_install = false;
    st_p3_from_stock.cancel_exits_to_stock = true;
    st_p3_from_stock.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st_p3_from_stock.handle_input(MenuInput::Back),
        MenuAction::BootStock
    );
    assert_eq!(
        st_p3_from_stock.handle_input(MenuInput::OkPress),
        MenuAction::BootStock
    );

    // 2c. Post-.up CMU (existing p3/p4 + live /dev/ffx00 is FactoryStock):
    // `confirm_return_to = ReturnScreen::MainWithUsb` ensures Back / Cancel from ConfirmInstall
    // reaches MainWithUsb so Restore Factory is never hidden even when launched from Stock Mazda Connect.
    let mut st_post_up = MenuState::new_main(
        "v0.5.2",
        Some("Greenlight"),
        Some(sample_usb("Greenlight 2.0.0")),
        true,
        true,
    );
    st_post_up.is_first_time_install = false;
    st_post_up.cancel_exits_to_stock = true;
    st_post_up.confirm_return_to = ReturnScreen::MainWithUsb;
    st_post_up.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st_post_up.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        }
    );
    assert_eq!(st_post_up.handle_input(MenuInput::Back), MenuAction::None);
    assert_eq!(st_post_up.screen, Screen::MainWithUsb { focus: 0 });
    assert!(st_post_up
        .main_menu_items()
        .contains(&MainMenuItem::RestoreFactory));

    // 3. Direct confirm-install with no USB found -> falls back cleanly to Main Menu
    let mut st_no_usb = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    st_no_usb.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(st_no_usb.screen, Screen::Main { focus: 0 });
}

#[test]
fn initial_screen_direct_confirm_restore_exit_to_caller_and_fallback() {
    // 4. Direct confirm-restore on Path A: Cancel/Back -> BootInstalled; unlocks live on 3 GB USB
    let mut st_res = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    st_res.apply_initial_screen(InitialScreen::ConfirmRestore);
    assert_eq!(
        st_res.screen,
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::ExitToCaller,
        }
    );
    assert_eq!(
        st_res.handle_input(MenuInput::Back),
        MenuAction::BootInstalled
    );
    // Locked (no 3 GB scratch media) -> RotateCw stays on Cancel, Ok returns BootInstalled
    st_res.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st_res.handle_input(MenuInput::OkPress),
        MenuAction::BootInstalled
    );
    // Plug in 3 GB USB -> unlocks Restore Factory!
    st_res.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::UsbDrive)));
    st_res.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st_res.handle_input(MenuInput::OkPress),
        MenuAction::UninstallStock
    );
    assert!(matches!(
        st_res.screen,
        Screen::Progress {
            kind: ProgressKind::Uninstalling,
            ..
        }
    ));

    // 5. Direct confirm-restore with allow_uninstall=false -> falls back cleanly to Main Menu
    let mut st_no_res = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, false);
    st_no_res.apply_initial_screen(InitialScreen::ConfirmRestore);
    assert_eq!(st_no_res.screen, Screen::Main { focus: 0 });
}

#[test]
fn bench_stdin_decoder_handles_uart_keys_ansi_arrows_crlf_and_esc() {
    let mut dec = BenchStdinDecoder::new();
    let mut out = Vec::new();
    let t0 = Instant::now();

    // Single-byte UART keys + hosted parse_stdin_key_byte compatibility
    for &b in b"jkJK+-duDUlrpbqQf* " {
        dec.push_byte(b, t0, &mut out);
    }
    assert_eq!(
        out,
        vec![
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::Left,
            MenuInput::Right,
            MenuInput::OkPress,
            MenuInput::Back,
            MenuInput::Back,
            MenuInput::Back,
            MenuInput::Favorite,
            MenuInput::Favorite,
        ]
    );
    out.clear();

    // Enter handling: lone \r, lone \n, and \r\n (deduped to ONE OkPress!), plus \n\n (two)
    for &b in b"\r\n\n\r\r\n" {
        dec.push_byte(b, t0, &mut out);
    }
    assert_eq!(
        out,
        vec![
            MenuInput::OkPress, // \r\n
            MenuInput::OkPress, // \n
            MenuInput::OkPress, // \r
            MenuInput::OkPress, // \r\n
        ]
    );
    out.clear();

    // ANSI CSI & SS3 arrow sequences (including parameterized CSI and ignored F-key)
    for &b in b"\x1b[B\x1b[A\x1b[C\x1b[D\x1bOB\x1bOA\x1b[1;5B\x1b[3~" {
        dec.push_byte(b, t0, &mut out);
    }
    assert_eq!(
        out,
        vec![
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::Right,
            MenuInput::Left,
            MenuInput::RotateCw,
            MenuInput::RotateCcw,
            MenuInput::RotateCw,
        ]
    );
    out.clear();

    // Standalone Esc flushes to Back after BENCH_STDIN_ESC_TIMEOUT (not before!)
    dec.push_byte(0x1b, t0, &mut out);
    dec.flush_timeout(t0 + Duration::from_millis(20), &mut out);
    assert!(out.is_empty());
    dec.flush_timeout(t0 + BENCH_STDIN_ESC_TIMEOUT, &mut out);
    assert_eq!(out, vec![MenuInput::Back]);
    out.clear();

    // Esc followed immediately by another key emits Back then decodes that key
    dec.push_byte(0x1b, t0, &mut out);
    dec.push_byte(b'j', t0 + Duration::from_millis(5), &mut out);
    assert_eq!(out, vec![MenuInput::Back, MenuInput::RotateCw]);
    out.clear();

    // Truncated CSI resets cleanly after abort timeout without emitting bogus events
    dec.push_byte(0x1b, t0, &mut out);
    dec.push_byte(b'[', t0 + Duration::from_millis(1), &mut out);
    dec.flush_timeout(t0 + Duration::from_millis(200), &mut out);
    assert!(out.is_empty());
    dec.push_byte(b'j', t0 + Duration::from_millis(201), &mut out);
    assert_eq!(out, vec![MenuInput::RotateCw]);

    // Hosted parse_stdin_key_byte keeps its exact frozen contract ('q' = Preempt, '\r'/'\n' = None)
    assert_eq!(parse_stdin_key_byte(b'q'), Some(MenuInput::Preempt));
    assert_eq!(parse_stdin_key_byte(b'\r'), None);
    assert_eq!(parse_stdin_key_byte(b'\n'), None);
}

#[test]
fn rotate_clamps_at_top_and_bottom_across_all_screens() {
    // 1. Main (3 rows: 0..=2)
    let mut main = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    main.handle_input(MenuInput::RotateCcw);
    assert_eq!(main.screen, Screen::Main { focus: 0 });
    for _ in 0..5 {
        main.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(main.screen, Screen::Main { focus: 2 });
    main.handle_input(MenuInput::RotateCcw);
    assert_eq!(main.screen, Screen::Main { focus: 1 });

    // 2. MainWithUsb (5 rows: 0..=4)
    let mut usb = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS")),
        true,
        true,
    );
    usb.handle_input(MenuInput::RotateCcw);
    assert_eq!(usb.screen, Screen::MainWithUsb { focus: 0 });
    for _ in 0..8 {
        usb.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(usb.screen, Screen::MainWithUsb { focus: 4 });

    // 3. Recovery (3 rows: 0..=2)
    let mut rec = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 5, true, true);
    rec.handle_input(MenuInput::RotateCcw);
    assert_eq!(
        rec.screen,
        Screen::Recovery {
            focus: 0,
            countdown_s: 5,
            paused: true
        }
    );
    for _ in 0..5 {
        rec.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(
        rec.screen,
        Screen::Recovery {
            focus: 2,
            countdown_s: 5,
            paused: true
        }
    );

    // 4. ConfirmInstall (2 rows: 0..=1)
    let mut ci = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS")),
        true,
        true,
    );
    for _ in 0..4 {
        ci.handle_input(MenuInput::RotateCw);
    } // row 4 = Install
    ci.handle_input(MenuInput::OkPress);
    ci.handle_input(MenuInput::RotateCcw);
    assert_eq!(
        ci.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb
        }
    );
    for _ in 0..4 {
        ci.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(
        ci.screen,
        Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb
        }
    );

    // 5. ConfirmUninstall (2 rows unlocked: 0..=1)
    let mut cu = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    cu.require_scratch_for_uninstall = false;
    cu.handle_input(MenuInput::RotateCw);
    cu.handle_input(MenuInput::RotateCw);
    cu.handle_input(MenuInput::OkPress);
    cu.handle_input(MenuInput::RotateCcw);
    assert_eq!(
        cu.screen,
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main
        }
    );
    for _ in 0..4 {
        cu.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(
        cu.screen,
        Screen::ConfirmUninstall {
            focus: 1,
            return_to: ReturnScreen::Main
        }
    );

    // 6. ParkedPopup (3 rows: 0..=2)
    let mut pop =
        MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), sample_usb("MyOS"), true);
    pop.handle_input(MenuInput::RotateCcw);
    assert_eq!(pop.screen, Screen::ParkedPopup { focus: 0 });
    for _ in 0..5 {
        pop.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(pop.screen, Screen::ParkedPopup { focus: 2 });
}

#[test]
fn progress_starts_at_zero_and_scratch_issue_and_error_transitions() {
    // Initial progress step MUST start at 0% "Preparing" (zero 22% -> 9% jump!)
    assert_eq!(FIRST_INSTALL_STEPS[0].pct, 0);
    assert_eq!(FIRST_INSTALL_STEPS[0].label, "Preparing");
    assert_eq!(INSTALL_STEPS[0].pct, 0);
    assert_eq!(INSTALL_STEPS[0].label, "Preparing");
    assert_eq!(UNINSTALL_STEPS[0].pct, 0);
    assert_eq!(UNINSTALL_STEPS[0].label, "Preparing");
    assert_eq!(FIRST_INSTALL_STEPS[1].label, "Restoring Mazda resources");
    assert_eq!(UNINSTALL_STEPS[1].label, "Restoring Mazda resources");

    // ScratchIssue sets amber notice and clears once valid ScratchMedia arrives
    let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    st.handle_input(MenuInput::ScratchIssueChanged(Some(
        ScratchIssue::UnformattedSd,
    )));
    assert_eq!(st.scratch_issue, Some(ScratchIssue::UnformattedSd));
    st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::SdCard)));
    assert_eq!(st.scratch_issue, None);

    // Status notice clears on next user navigation
    st.status_notice = Some("Could not save default.".to_string());
    st.handle_input(MenuInput::RotateCw);
    assert!(st.status_notice.is_none());

    // Error screen with can_return_to_menu=true returns to Main on OK or Back
    let mut err_menu = MenuState::new_error(
        "v0.4.0",
        ErrorScreenKind::UpdateFailedPreWrite {
            code: "E-UPD-ROOTFS",
            detail: "missing initramfs.cpio.zst".to_string(),
        },
        true,
    );
    assert_eq!(err_menu.handle_input(MenuInput::OkPress), MenuAction::None);
    assert_eq!(err_menu.screen, Screen::Main { focus: 0 });

    // Error screen with can_return_to_menu=false triggers Restart on OK and ignores Back
    let mut err_reboot = MenuState::new_error(
        "v0.4.0",
        ErrorScreenKind::RecoverySafeToResume {
            code: "E-INS-EXEC",
            detail: "copy interrupted".to_string(),
        },
        false,
    );
    assert_eq!(err_reboot.handle_input(MenuInput::Back), MenuAction::None);
    assert_eq!(
        err_reboot.handle_input(MenuInput::OkPress),
        MenuAction::Restart
    );

    // sanitize_error_detail strips control chars and bounds length cleanly
    assert_eq!(
        sanitize_error_detail("line1\n\t\x1b[31merr\x00  line2"),
        "line1 [31merr line2"
    );
    assert!(sanitize_error_detail(&"x".repeat(400)).len() <= MAX_ERROR_DETAIL_LEN);

    // UnsupportedStorage refusal screen exits cleanly on OK or Back with zero writes
    let mut unsup = MenuState::new_error(
        "v0.4.0",
        ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
        false,
    );
    assert_eq!(
        ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" }.button_label(false),
        "Exit"
    );
    assert_eq!(
        ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" }.diagnostic_code(),
        Some("CMU-B1-01")
    );
    assert_eq!(unsup.handle_input(MenuInput::Back), MenuAction::Restart);
    assert_eq!(unsup.handle_input(MenuInput::OkPress), MenuAction::Restart);
}

#[test]
fn action_complete_enforces_restore_unplug_gate_and_install_auto_restart_reverse_guard() {
    // ActionComplete(Restore) enforces hard USB/SD-removal gate (OK & Tick1s ignored while
    // media_removed=false), unlocks live on WatchedMediaRemoved, and still honors FMVSS 111
    // Reverse interlock!
    let mut restore_done = MenuState::new_complete("v0.4.0", CompleteKind::Restore, false);
    assert_eq!(restore_done.handle_input(MenuInput::Back), MenuAction::None);
    assert_eq!(
        restore_done.handle_input(MenuInput::Tick1s),
        MenuAction::None,
        "Restore Complete MUST NOT auto-restart while USB/SD is still plugged in"
    );
    assert_eq!(
        restore_done.handle_input(MenuInput::OkPress),
        MenuAction::None,
        "Restore Complete Restart MUST stay gated while USB/SD drive is still plugged in"
    );
    restore_done.handle_input(MenuInput::WatchedMediaRemoved);
    assert_eq!(
        restore_done.screen,
        Screen::ActionComplete {
            kind: CompleteKind::Restore,
            media_removed: true,
            auto_restart_s: None,
        }
    );
    assert_eq!(
        restore_done.handle_input_with_reverse_guard(MenuInput::OkPress, true),
        MenuAction::None,
        "FMVSS 111 Reverse interlock MUST block Restart while in Reverse"
    );
    assert_eq!(
        restore_done.handle_input_with_reverse_guard(MenuInput::OkPress, false),
        MenuAction::Restart
    );

    // ActionComplete(Install / Update) does NOT require USB unplug: starts a 3s auto-restart
    // countdown, allows immediate OK restart even while media_removed=false, and honors
    // FMVSS 111 Reverse interlock on BOTH Tick1s auto-restart and OK press!
    for kind in [CompleteKind::Install, CompleteKind::Update] {
        let mut done = MenuState::new_complete("v0.4.0", kind, false);
        assert_eq!(
            done.screen,
            Screen::ActionComplete {
                kind,
                media_removed: false,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            }
        );
        assert!(done.input_needs_reverse_check(&MenuInput::Tick1s));
        assert_eq!(
            done.handle_input_with_reverse_guard(MenuInput::OkPress, true),
            MenuAction::None,
            "FMVSS 111 Reverse interlock MUST block immediate OK Restart"
        );
        assert_eq!(done.handle_input(MenuInput::Tick1s), MenuAction::None);
        assert_eq!(
            done.screen,
            Screen::ActionComplete {
                kind,
                media_removed: false,
                auto_restart_s: Some(2),
            }
        );
        assert_eq!(done.handle_input(MenuInput::Tick1s), MenuAction::None);
        assert_eq!(
            done.screen,
            Screen::ActionComplete {
                kind,
                media_removed: false,
                auto_restart_s: Some(1),
            }
        );
        // Reverse engaged on final tick holds at 1s and suppresses Restart!
        let (act, sup, changed) = done.handle_input_with_change_report(MenuInput::Tick1s, true);
        assert_eq!(act, MenuAction::None);
        assert_eq!(sup, Some(MenuAction::Restart));
        assert!(!changed);
        assert_eq!(
            done.screen,
            Screen::ActionComplete {
                kind,
                media_removed: false,
                auto_restart_s: Some(1),
            }
        );
        // Clearing Reverse lets final tick auto-restart cleanly!
        assert_eq!(
            done.handle_input_with_reverse_guard(MenuInput::Tick1s, false),
            MenuAction::Restart
        );

        // Immediate OK press restarts right away without waiting for 3s or USB unplug!
        let mut fast_ok = MenuState::new_complete("v0.4.0", kind, false);
        assert_eq!(
            fast_ok.handle_input_with_reverse_guard(MenuInput::OkPress, false),
            MenuAction::Restart
        );
    }
}

#[test]
fn visual_change_report_skips_redraw_on_noop_tick_release_and_clamped_scroll() {
    let mut st = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(sample_usb("Greenlight")),
        true,
        false,
    );
    st.is_first_time_install = true;
    st.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::ExitToCaller,
        }
    );

    // No-op inputs on ConfirmInstall MUST report `visual_changed == false` and skip Reverse IO.
    assert!(!st.input_needs_reverse_check(&MenuInput::Tick1s));
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::Tick1s, false);
    assert_eq!((act, sup, changed), (MenuAction::None, None, false));

    assert!(!st.input_needs_reverse_check(&MenuInput::OkRelease));
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::OkRelease, false);
    assert_eq!((act, sup, changed), (MenuAction::None, None, false));

    // Clamped scroll past row 0 -> 0 redraws!
    assert!(!st.input_needs_reverse_check(&MenuInput::RotateCcw));
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCcw, false);
    assert_eq!((act, sup, changed), (MenuAction::None, None, false));

    // Real scroll 0 -> 1 triggers redraw!
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCw, false);
    assert_eq!((act, sup, changed), (MenuAction::None, None, true));
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::ExitToCaller,
        }
    );

    // Clamped scroll past row 1 -> 0 redraws!
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCw, false);
    assert_eq!((act, sup, changed), (MenuAction::None, None, false));

    // Reverse-suppressed OK click rolls back `Progress` -> `visual_changed == false`!
    assert!(st.input_needs_reverse_check(&MenuInput::OkPress));
    let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::OkPress, true);
    assert_eq!(act, MenuAction::None);
    assert!(matches!(sup, Some(MenuAction::InstallUsb(_))));
    assert!(!changed);

    // Active Recovery countdown STILL needs Reverse check + redraw on Tick1s; paused does not.
    let mut rec = MenuState::new_recovery("v2.0.0", Some("Greenlight"), 3, false, false);
    assert!(rec.input_needs_reverse_check(&MenuInput::Tick1s));
    let (act, _, changed) = rec.handle_input_with_change_report(MenuInput::Tick1s, false);
    assert_eq!(act, MenuAction::None);
    assert!(changed);
    let (_, _, changed_pause) = rec.handle_input_with_change_report(MenuInput::Back, false);
    assert!(changed_pause);
    assert!(!rec.input_needs_reverse_check(&MenuInput::Tick1s));
    let (act, _, changed_idle) = rec.handle_input_with_change_report(MenuInput::Tick1s, false);
    assert_eq!((act, changed_idle), (MenuAction::None, false));
}

#[test]
fn usb_inserted_preserves_logical_item_identity_across_every_row_and_policy() {
    let t0 = Instant::now();
    let t_after = t0 + USB_MUTATION_PRESS_INHIBIT;

    // 1. Installed menu (`allow_install=true, allow_uninstall=true`): USB rows append BELOW
    //    core rows (`BootInstalled=0, BootStock=1, RestoreFactory=2, TryUsb=3, InstallUsb=4`).
    //    Every existing row preserves BOTH its exact logical item and its exact index.
    let cases = [
        (
            0usize,
            MainMenuItem::BootInstalled,
            MenuAction::BootInstalled,
        ),
        (1usize, MainMenuItem::BootStock, MenuAction::BootStock),
        (2usize, MainMenuItem::RestoreFactory, MenuAction::None),
    ];
    for (start_row, expected_item, expected_ok) in cases {
        let mut st = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, true);
        for _ in 0..start_row {
            st.handle_input_at(MenuInput::RotateCw, t0);
        }
        assert_eq!(st.screen, Screen::Main { focus: start_row });
        assert_eq!(st.focused_main_item(), Some(expected_item));

        st.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("MyOS")]), t0);
        assert_eq!(
            st.screen,
            Screen::MainWithUsb { focus: start_row },
            "USB insertion must not shift existing row {expected_item:?}"
        );
        assert_eq!(st.focused_main_item(), Some(expected_item));
        assert_eq!(
            st.main_menu_items(),
            vec![
                MainMenuItem::BootInstalled,
                MainMenuItem::BootStock,
                MainMenuItem::RestoreFactory,
                MainMenuItem::TryUsb,
                MainMenuItem::InstallUsb,
            ]
        );
        assert_eq!(st.handle_input_at(MenuInput::OkPress, t_after), expected_ok);
        if expected_item == MainMenuItem::RestoreFactory {
            assert_eq!(
                st.screen,
                Screen::ConfirmUninstall {
                    focus: 0,
                    return_to: ReturnScreen::MainWithUsb,
                }
            );
        }
    }

    // 2. Try-only (`allow_install=false, allow_uninstall=true`): appends TryUsb at index 3.
    let mut st_try_only = MenuState::new_main("v2.0.0", Some("Greenlight"), None, false, true);
    st_try_only.handle_input_at(MenuInput::RotateCw, t0);
    assert_eq!(
        st_try_only.focused_main_item(),
        Some(MainMenuItem::BootStock)
    );
    st_try_only.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("MyOS")]), t0);
    assert_eq!(st_try_only.screen, Screen::MainWithUsb { focus: 1 });
    assert_eq!(
        st_try_only.focused_main_item(),
        Some(MainMenuItem::BootStock)
    );
    assert_eq!(
        st_try_only.main_menu_items(),
        vec![
            MainMenuItem::BootInstalled,
            MainMenuItem::BootStock,
            MainMenuItem::RestoreFactory,
            MainMenuItem::TryUsb,
        ]
    );
    assert_eq!(
        st_try_only.handle_input_at(MenuInput::OkPress, t_after),
        MenuAction::BootStock
    );

    // 3. First-time menu (`allow_install=true, allow_uninstall=false`): appends TryUsb=2, InstallUsb=3.
    let mut st_no_uninst = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, false);
    st_no_uninst.handle_input_at(MenuInput::RotateCw, t0);
    assert_eq!(
        st_no_uninst.focused_main_item(),
        Some(MainMenuItem::BootStock)
    );
    st_no_uninst.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("MyOS")]), t0);
    assert_eq!(st_no_uninst.screen, Screen::MainWithUsb { focus: 1 });
    assert_eq!(
        st_no_uninst.main_menu_items(),
        vec![
            MainMenuItem::BootInstalled,
            MainMenuItem::BootStock,
            MainMenuItem::TryUsb,
            MainMenuItem::InstallUsb,
        ]
    );
    assert_eq!(
        st_no_uninst.handle_input_at(MenuInput::OkPress, t_after),
        MenuAction::BootStock
    );
}

#[test]
fn usb_removed_preserves_non_usb_focus_and_falls_back_safely_from_usb_rows() {
    let t0 = Instant::now();
    let t_after = t0 + USB_MUTATION_PRESS_INHIBIT;

    // 1. Unplug while focused on any non-USB row preserves that exact logical item.
    for (row, item) in [
        (0usize, MainMenuItem::BootInstalled),
        (1usize, MainMenuItem::BootStock),
        (2usize, MainMenuItem::RestoreFactory),
    ] {
        let mut st = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS")),
            true,
            true,
        );
        for _ in 0..row {
            st.handle_input_at(MenuInput::RotateCw, t0);
        }
        assert_eq!(st.focused_main_item(), Some(item));
        st.handle_input_at(MenuInput::UsbRemoved, t0);
        assert_eq!(st.screen, Screen::Main { focus: row });
        assert_eq!(st.focused_main_item(), Some(item));
    }

    // 2. Unplug while focused on TryUsb or InstallUsb falls back safely to BootInstalled (row 0),
    //    never landing on RestoreFactory!
    for (usb_row, usb_item) in [
        (3usize, MainMenuItem::TryUsb),
        (4usize, MainMenuItem::InstallUsb),
    ] {
        let mut st = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS")),
            true,
            true,
        );
        for _ in 0..usb_row {
            st.handle_input_at(MenuInput::RotateCw, t0);
        }
        assert_eq!(st.focused_main_item(), Some(usb_item));
        st.handle_input_at(MenuInput::UsbRemoved, t0);
        assert_eq!(st.screen, Screen::Main { focus: 0 });
        assert_eq!(st.focused_main_item(), Some(MainMenuItem::BootInstalled));
        // Confirm press right after unplug is inhibited; after 400 ms boots installed OS safely.
        assert_eq!(
            st.handle_input_at(MenuInput::OkPress, t0 + Duration::from_millis(100)),
            MenuAction::None
        );
        assert_eq!(
            st.handle_input_at(MenuInput::OkPress, t_after),
            MenuAction::BootInstalled
        );
    }

    // 3. Unplug while on ConfirmInstall returns to Main { focus: 0 } and inhibits immediate OK.
    let mut st_ci = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS")),
        true,
        true,
    );
    for _ in 0..4 {
        st_ci.handle_input_at(MenuInput::RotateCw, t0);
    }
    assert_eq!(
        st_ci.handle_input_at(MenuInput::OkPress, t0),
        MenuAction::None
    );
    assert!(matches!(st_ci.screen, Screen::ConfirmInstall { .. }));
    st_ci.handle_input_at(MenuInput::UsbRemoved, t0);
    assert_eq!(st_ci.screen, Screen::Main { focus: 0 });
    assert_eq!(
        st_ci.handle_input_at(MenuInput::OkPress, t0 + Duration::from_millis(200)),
        MenuAction::None
    );
    assert_eq!(
        st_ci.handle_input_at(MenuInput::OkPress, t_after),
        MenuAction::BootInstalled
    );
}

#[test]
fn usb_mutation_press_inhibit_blocks_ok_for_400ms_while_keeping_scroll_responsive() {
    assert_eq!(USB_MUTATION_PRESS_INHIBIT, Duration::from_millis(400));
    let t0 = Instant::now();

    // 1. Dynamic USB insertion arms 400 ms OkPress inhibit while keeping scrolling responsive.
    let mut st = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, true);
    let (act, sup, changed) = st.handle_input_with_change_report_at(
        MenuInput::UsbInserted(vec![sample_usb("MyOS")]),
        false,
        t0,
    );
    assert_eq!((act, sup, changed), (MenuAction::None, None, true));
    assert!(st.is_usb_press_inhibited_at(t0));
    assert_eq!(
        st.usb_press_inhibit_remaining(t0 + Duration::from_millis(150)),
        Some(Duration::from_millis(250))
    );

    // Immediate OkPress at +0 ms and +100 ms are silently rejected (no redraw, no Reverse warn).
    for dt_ms in [0u64, 100] {
        let (act, sup, changed) = st.handle_input_with_change_report_at(
            MenuInput::OkPress,
            true,
            t0 + Duration::from_millis(dt_ms),
        );
        assert_eq!((act, sup, changed), (MenuAction::None, None, false));
    }

    // Scrolling during the 400 ms window stays immediately responsive and NEVER cancels the guard.
    for (step, dt_ms) in [(1usize, 120u64), (2, 160), (3, 200), (4, 240)] {
        let (act, sup, changed) = st.handle_input_with_change_report_at(
            MenuInput::RotateCw,
            false,
            t0 + Duration::from_millis(dt_ms),
        );
        assert_eq!((act, sup, changed), (MenuAction::None, None, true));
        assert_eq!(st.screen, Screen::MainWithUsb { focus: step });
    }
    assert_eq!(st.focused_main_item(), Some(MainMenuItem::InstallUsb));

    // Commander Push at +399 ms (1 ms before expiry) MUST still be rejected on InstallUsb!
    let (act, sup, changed) = st.handle_input_with_change_report_at(
        MenuInput::OkPress,
        false,
        t0 + Duration::from_millis(399),
    );
    assert_eq!((act, sup, changed), (MenuAction::None, None, false));
    assert_eq!(st.screen, Screen::MainWithUsb { focus: 4 });

    // At +400 ms exact boundary, Commander Push succeeds normally and opens ConfirmInstall!
    assert!(!st.is_usb_press_inhibited_at(t0 + Duration::from_millis(400)));
    let (act, sup, changed) = st.handle_input_with_change_report_at(
        MenuInput::OkPress,
        false,
        t0 + Duration::from_millis(400),
    );
    assert_eq!((act, sup, changed), (MenuAction::None, None, true));
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        }
    );
}

#[test]
fn usb_mutation_press_inhibit_handles_duplicate_swap_recovery_and_policy_change() {
    let t1 = Instant::now();

    // 1. Idempotent duplicate UsbInserted with identical bundle MUST NOT re-arm press-inhibit.
    let mut st_dup = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS")),
        true,
        true,
    );
    for _ in 0..3 {
        st_dup.handle_input_at(MenuInput::RotateCw, t1); // focus 3 = TryUsb
    }
    st_dup.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("MyOS")]), t1);
    assert!(!st_dup.is_usb_press_inhibited_at(t1));
    assert_eq!(st_dup.focused_main_item(), Some(MainMenuItem::TryUsb));
    assert!(matches!(
        st_dup.handle_input_at(MenuInput::OkPress, t1),
        MenuAction::TryUsb(_)
    ));

    // 2. Different USB bundle arriving while on ConfirmInstall resets focus to Cancel (0) + inhibits OK.
    let mut st_swap = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(sample_usb("StickA")),
        true,
        true,
    );
    for _ in 0..4 {
        st_swap.handle_input_at(MenuInput::RotateCw, t1);
    }
    st_swap.handle_input_at(MenuInput::OkPress, t1);
    st_swap.handle_input_at(MenuInput::RotateCw, t1); // focus 1 = Install
    assert_eq!(
        st_swap.screen,
        Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb,
        }
    );
    st_swap.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("StickB")]), t1);
    assert_eq!(
        st_swap.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        }
    );
    assert!(st_swap.is_usb_press_inhibited_at(t1));
    assert_eq!(
        st_swap.handle_input_at(MenuInput::OkPress, t1 + Duration::from_millis(100)),
        MenuAction::None
    );

    // 3. UsbInserted on Recovery does not change its rows or falsely inhibit OK.
    let mut rec = MenuState::new_recovery("v2.0.0", Some("Greenlight"), 5, true, true);
    rec.handle_input_at(MenuInput::UsbInserted(vec![sample_usb("MyOS")]), t1);
    assert!(!rec.is_usb_press_inhibited_at(t1));
    assert_eq!(
        rec.handle_input_at(MenuInput::OkPress, t1),
        MenuAction::BootStock
    );

    // 4. Dynamic set_allow_install_at(false) while on InstallUsb falls back safely to TryUsb + inhibits OK.
    let mut st_pol = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(sample_usb("MyOS")),
        true,
        true,
    );
    for _ in 0..4 {
        st_pol.handle_input_at(MenuInput::RotateCw, t1);
    }
    assert_eq!(st_pol.focused_main_item(), Some(MainMenuItem::InstallUsb));
    st_pol.set_allow_install_at(false, t1);
    assert_eq!(st_pol.focused_main_item(), Some(MainMenuItem::TryUsb));
    assert!(st_pol.is_usb_press_inhibited_at(t1));
    assert_eq!(
        st_pol.handle_input_at(MenuInput::OkPress, t1 + Duration::from_millis(200)),
        MenuAction::None
    );
    assert!(matches!(
        st_pol.handle_input_at(MenuInput::OkPress, t1 + USB_MUTATION_PRESS_INHIBIT),
        MenuAction::TryUsb(_)
    ));
}

#[test]
fn same_os_upgrade_first_time_and_os_swap_scenarios() {
    // short_sha8 edge cases
    assert_eq!(short_sha8(None), None);
    assert_eq!(short_sha8(Some("")), None);
    assert_eq!(short_sha8(Some("fe329cd")), None);
    assert_eq!(short_sha8(Some("zzzzzzzz1234")), None);
    assert_eq!(short_sha8(Some("  FE329CDE00112233  ")), Some("FE329CDE"));
    assert_eq!(short_sha8(Some("→→→→→→→→")), None);

    // UPGRADE_STEPS contract
    assert_eq!(UPGRADE_STEPS[0].pct, 0);
    assert_eq!(UPGRADE_STEPS[0].label, "Preparing");
    assert_eq!(UPGRADE_STEPS[1].label, "Upgrading");
    assert_eq!(UPGRADE_STEPS[2].pct, 100);
    assert_eq!(UPGRADE_STEPS[2].label, "Complete");
    assert!(UPGRADE_STEPS[2].done);

    let sha_new = "aab38211".to_string() + &"1".repeat(56);

    // 1. First-time install -> never an upgrade, enters FirstTimeInstall
    let mut usb_gl_dev = sample_usb("Greenlight");
    usb_gl_dev.id = Some("greenlight".to_string());
    usb_gl_dev.version = Some("2.0.0".to_string());
    usb_gl_dev.initramfs_sha256 = Some(sha_new);

    let mut st_first = MenuState::new_main("v2.0.0", None, Some(usb_gl_dev), true, false);
    st_first.is_first_time_install = true;
    assert!(!st_first.is_same_os_upgrade());
    assert_eq!(st_first.upgrade_sha_transition(), None);
    st_first.apply_initial_screen(InitialScreen::ConfirmInstall);
    st_first.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_first.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_first.screen,
        Screen::Progress {
            kind: ProgressKind::FirstTimeInstall,
            ..
        }
    ));
}

#[test]
fn os_swap_distinct_id_and_unnamed_fallback_scenarios() {
    let sha_old = "FE329CDE".to_string() + &"0".repeat(56);
    let sha_new = "aab38211".to_string() + &"1".repeat(56);

    // 2. OS swap (Greenlight -> OtherOS, distinct ids even if names match) -> Installing
    let mut usb_other = sample_usb("OtherOS");
    usb_other.id = Some("otheros".to_string());
    usb_other.version = Some("1.0.0".to_string());
    usb_other.initramfs_sha256 = Some(sha_new);
    let mut st_swap = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(usb_other.clone()),
        true,
        true,
    );
    st_swap.installed_id = Some("greenlight".to_string());
    st_swap.installed_version = Some("2.0.0".to_string());
    st_swap.installed_rootfs_sha256 = Some(sha_old);
    assert!(!st_swap.is_same_os_upgrade());
    assert_eq!(st_swap.upgrade_sha_transition(), None);
    st_swap.apply_initial_screen(InitialScreen::ConfirmInstall);
    st_swap.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_swap.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_swap.screen,
        Screen::Progress {
            kind: ProgressKind::Installing,
            ..
        }
    ));

    // Distinct non-empty ids MUST override matching display names
    let mut usb_same_name_diff_id = usb_other;
    usb_same_name_diff_id.name = "Greenlight".to_string();
    let mut st_diff_id = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(usb_same_name_diff_id),
        true,
        true,
    );
    st_diff_id.installed_id = Some("greenlight".to_string());
    assert!(!st_diff_id.is_same_os_upgrade());

    // Fallback when either id is omitted: matches on non-<unnamed> name case-insensitively,
    // and rejects `<unnamed>` vs `<unnamed>`.
    let mut usb_unnamed = sample_usb(DEFAULT_UNNAMED_OS);
    usb_unnamed.id = None;
    let st_unnamed = MenuState::new_main("v2.0.0", None, Some(usb_unnamed), true, true);
    assert!(!st_unnamed.is_same_os_upgrade());
}

#[test]
fn same_os_release_and_non_release_dev_sha_transitions() {
    let sha_old = "FE329CDE".to_string() + &"0".repeat(56);
    let sha_new = "aab38211".to_string() + &"1".repeat(56);

    let mut usb_gl_dev = sample_usb("Greenlight");
    usb_gl_dev.id = Some("greenlight".to_string());
    usb_gl_dev.version = Some("2.0.0".to_string());
    usb_gl_dev.initramfs_sha256 = Some(sha_new.clone());

    // 3. Release upgrade (Greenlight 2.0.0 -> 2.1.0) -> Upgrading, no SHA transition
    let mut usb_gl_rel = usb_gl_dev.clone();
    usb_gl_rel.version = Some("2.1.0".to_string());
    let mut st_rel =
        MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_gl_rel), true, true);
    st_rel.installed_id = Some("GREENLIGHT".to_string());
    st_rel.installed_version = Some("2.0.0".to_string());
    st_rel.installed_rootfs_sha256 = Some(sha_old.clone());
    assert!(st_rel.is_same_os_upgrade());
    assert_eq!(st_rel.upgrade_sha_transition(), None);
    st_rel.apply_initial_screen(InitialScreen::ConfirmInstall);
    st_rel.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_rel.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_rel.screen,
        Screen::Progress {
            kind: ProgressKind::Upgrading,
            ..
        }
    ));

    // 4. Non-release dev upgrade (Greenlight 2.0.0 -> 2.0.0, distinct rootfs SHAs)
    let mut st_dev = MenuState::new_main(
        "v2.0.0",
        Some("Greenlight"),
        Some(usb_gl_dev.clone()),
        true,
        true,
    );
    st_dev.installed_id = Some("greenlight".to_string());
    st_dev.installed_version = Some("2.0.0".to_string());
    st_dev.installed_rootfs_sha256 = Some(sha_old.clone());
    assert!(st_dev.is_same_os_upgrade());
    assert_eq!(
        st_dev.upgrade_sha_transition(),
        Some(("fe329cde".to_string(), "aab38211".to_string()))
    );

    // Identical rootfs SHA -> None
    let mut st_same_sha = st_dev.clone();
    st_same_sha.installed_rootfs_sha256 = Some(sha_new.to_ascii_uppercase());
    assert_eq!(st_same_sha.upgrade_sha_transition(), None);

    // Effective rootfs SHA-256 reads `initramfs_sha256` directly!
    let mut usb_unified = usb_gl_dev.clone();
    usb_unified.initramfs_sha256 = Some(sha_new.clone());
    assert_eq!(
        usb_unified.effective_rootfs_sha256(),
        Some(sha_new.as_str())
    );
    let mut st_unified =
        MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_unified), true, true);
    st_unified.installed_id = Some("greenlight".to_string());
    st_unified.installed_version = Some("2.0.0".to_string());
    st_unified.installed_rootfs_sha256 = Some(sha_old.clone());
    assert_eq!(
        st_unified.upgrade_sha_transition(),
        Some(("fe329cde".to_string(), "aab38211".to_string()))
    );

    // Versionless (None -> None) with distinct SHAs -> Some((old8, new8))
    let mut usb_verless = usb_gl_dev;
    usb_verless.version = None;
    let mut st_verless =
        MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_verless), true, true);
    st_verless.installed_id = Some("greenlight".to_string());
    st_verless.installed_version = None;
    st_verless.installed_rootfs_sha256 = Some(sha_old);
    assert_eq!(
        st_verless.upgrade_sha_transition(),
        Some(("fe329cde".to_string(), "aab38211".to_string()))
    );

    st_dev.apply_initial_screen(InitialScreen::ConfirmInstall);
    st_dev.handle_input(MenuInput::RotateCw);
    assert!(matches!(
        st_dev.handle_input(MenuInput::OkPress),
        MenuAction::InstallUsb(_)
    ));
    assert!(matches!(
        st_dev.screen,
        Screen::Progress {
            kind: ProgressKind::Upgrading,
            ..
        }
    ));
}

#[test]
fn multi_mzd_usb_picker_routes_try_install_back_and_hotplug_cleanly() {
    let b1 = sample_usb("Greenlight");
    let b2 = sample_usb("AlpineAuto");
    let b3 = sample_usb("FedoraMzd");

    // 1. MainWithUsb with 3 bundles -> TryUsb opens UsbPicker(Try), selecting #2 emits TryUsb(b2).
    let mut st = MenuState::new_main_with_bundles(
        "v0.6.0",
        Some("Greenlight"),
        vec![b1.clone(), b2.clone(), b3.clone()],
        true,
        true,
    );
    assert!(st.has_multiple_usb_bundles());
    for _ in 0..3 {
        st.handle_input(MenuInput::RotateCw);
    }
    assert_eq!(st.focused_main_item(), Some(MainMenuItem::TryUsb));
    assert_eq!(st.handle_input(MenuInput::OkPress), MenuAction::None);
    assert_eq!(
        st.screen,
        Screen::UsbPicker {
            focus: 0,
            intent: UsbPickerIntent::Try,
            return_to: ReturnScreen::MainWithUsb,
        }
    );
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(
        st.handle_input(MenuInput::OkPress),
        MenuAction::TryUsb(Box::new(b2.clone()))
    );

    // 2. InstallUsb -> UsbPicker(Install) -> pick #3 -> ConfirmInstall -> Back returns to UsbPicker!
    st.screen = Screen::MainWithUsb { focus: 4 };
    assert_eq!(st.handle_input(MenuInput::OkPress), MenuAction::None);
    assert!(matches!(
        st.screen,
        Screen::UsbPicker {
            intent: UsbPickerIntent::Install,
            ..
        }
    ));
    st.handle_input(MenuInput::RotateCw);
    st.handle_input(MenuInput::RotateCw);
    assert_eq!(st.handle_input(MenuInput::OkPress), MenuAction::None);
    assert_eq!(st.selected_usb, 2);
    assert_eq!(
        st.screen,
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::UsbPicker { from_caller: false },
        }
    );
    assert_eq!(st.handle_input(MenuInput::Back), MenuAction::None);
    assert_eq!(
        st.screen,
        Screen::UsbPicker {
            focus: 2,
            intent: UsbPickerIntent::Install,
            return_to: ReturnScreen::MainWithUsb,
        }
    );

    // 3. InitialScreen::ConfirmInstall with 2+ bundles opens UsbPicker(ExitToCaller); Back exits to caller.
    let mut st_direct = MenuState::new_main_with_bundles(
        "v0.6.0",
        Some("Greenlight"),
        vec![b1.clone(), b2.clone()],
        true,
        true,
    );
    st_direct.apply_initial_screen(InitialScreen::ConfirmInstall);
    assert_eq!(
        st_direct.screen,
        Screen::UsbPicker {
            focus: 0,
            intent: UsbPickerIntent::Install,
            return_to: ReturnScreen::ExitToCaller,
        }
    );
    assert_eq!(
        st_direct.handle_input(MenuInput::Back),
        MenuAction::BootInstalled
    );

    // 4. USB removal from UsbPicker returns safely to Main { focus: 0 }.
    st.handle_input(MenuInput::UsbRemoved);
    assert_eq!(st.screen, Screen::Main { focus: 0 });
    assert!(st.usb_bundles.is_empty());
}
