// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::canvas::wrap_lines;
use super::modal_screens::format_restore_factory_subtitle;
use super::*;
use crate::font_inter::INTER_REG_22;
use crate::state::{
    CompleteKind, DefaultOsChoice, ErrorScreenKind, MenuState, ProgressKind, ReturnScreen,
    ScratchIssue, ScratchMedia, Screen, UsbBundleInfo,
};
use std::path::PathBuf;

fn sample_render_usb(id: &str, name: &str, version: Option<&str>) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_path: PathBuf::from(format!("/mnt/usb/{id}.mzd")),
        id: Some(id.to_string()),
        name: name.to_string(),
        version: version.map(ToString::to_string),
        kernel_sha256: "00".repeat(32),
        dtb_sha256: "22".repeat(32),
        initramfs_sha256: None,
        two_stage: None,
        cmdline: None,
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
        rootfs_install_error: None,
    }
}

fn base_render_state(
    screen: Screen,
    usb: Option<UsbBundleInfo>,
    default_os: DefaultOsChoice,
    scratch_media: Option<ScratchMedia>,
) -> MenuState {
    let mut state = MenuState::new_main("v0.4.0", Some("Greenlight"), usb, true, true);
    state.installed_id = Some("greenlight".to_string());
    state.installed_version = Some("0.4.0".to_string());
    state.default_os = default_os;
    state.scratch_media = scratch_media;
    state.screen = screen;
    state
}

#[test]
fn all_screens_render_distinct_non_blank_800x480_frames() {
    let usb = sample_render_usb("myos", "MyOS", Some("1.0"));
    let screens = [
        (
            Screen::Main { focus: 0 },
            None,
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::Main { focus: 1 },
            None,
            DefaultOsChoice::Stock,
            None,
        ),
        (
            Screen::Recovery {
                focus: 0,
                countdown_s: 12,
                paused: false,
            },
            None,
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::MainWithUsb { focus: 0 },
            Some(usb.clone()),
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main,
            },
            None,
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::ConfirmUninstall {
                focus: 1,
                return_to: ReturnScreen::Main,
            },
            None,
            DefaultOsChoice::Custom,
            Some(ScratchMedia::UsbDrive),
        ),
        (
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb,
            },
            Some(usb.clone()),
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::ParkedPopup { focus: 0 },
            Some(usb.clone()),
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::Progress {
                kind: ProgressKind::FirstTimeInstall,
                step_idx: 1,
                pct_override: None,
                eta_secs_override: None,
            },
            Some(usb.clone()),
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::Progress {
                kind: ProgressKind::Installing,
                step_idx: 1,
                pct_override: None,
                eta_secs_override: None,
            },
            Some(usb),
            DefaultOsChoice::Custom,
            None,
        ),
        (
            Screen::Progress {
                kind: ProgressKind::Uninstalling,
                step_idx: 1,
                pct_override: None,
                eta_secs_override: None,
            },
            None,
            DefaultOsChoice::Custom,
            Some(ScratchMedia::SdCard),
        ),
    ];

    let mut c = Canvas::new();
    for (scr, u, def_os, scratch) in screens {
        let st = base_render_state(scr.clone(), u, def_os, scratch);
        render_menu(&st, &mut c);
        let non_bg = c.pixels.iter().filter(|&&p| p != COL_BG).count();
        assert!(
            non_bg > 5_000,
            "screen {scr:?} rendered too few non-bg pixels ({non_bg})"
        );
    }
}

#[test]
fn confirm_uninstall_unlocked_renders_red_focus_bar_and_locked_renders_amber_gate() {
    let mut c = Canvas::new();
    let st_locked = base_render_state(
        Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main,
        },
        None,
        DefaultOsChoice::Custom,
        None,
    );
    render_menu(&st_locked, &mut c);
    assert!(c.pixels.contains(&COL_AMBER));
    assert!(!c.pixels.contains(&COL_DANGER_BG));

    let mut st_ready = st_locked.clone();
    st_ready.scratch_media = Some(ScratchMedia::UsbDrive);
    st_ready.screen = Screen::ConfirmUninstall {
        focus: 1,
        return_to: ReturnScreen::Main,
    };
    render_menu(&st_ready, &mut c);
    assert!(c.pixels.contains(&COL_DANGER_BG));
    assert!(c.pixels.contains(&COL_WHITE));
    assert!(!c.pixels.contains(&COL_AMBER));

    // Legacy non-p3 Split-TOOB confirm renders red focus bar without amber scratch notice
    let mut st_legacy = st_locked;
    st_legacy.require_scratch_for_uninstall = false;
    st_legacy.scratch_media = None;
    st_legacy.screen = Screen::ConfirmUninstall {
        focus: 1,
        return_to: ReturnScreen::Main,
    };
    render_menu(&st_legacy, &mut c);
    assert!(c.pixels.contains(&COL_DANGER_BG));
    assert!(!c.pixels.contains(&COL_AMBER));
}

#[test]
fn unified_confirm_install_variants_and_inline_versions_render_distinctly() {
    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);

    let mut usb_same = sample_render_usb("greenlight", "Greenlight", Some("0.5.0"));
    usb_same.bundled_mzd_boot_sha256 = Some(sha_a.clone());
    usb_same.bundled_mzd_boot_version = Some("0.4.0".to_string());

    let mut st_same = base_render_state(
        Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        },
        Some(usb_same.clone()),
        DefaultOsChoice::Custom,
        None,
    );
    st_same.installed_mzd_boot_sha256 = Some(sha_a);

    usb_same.id = Some("myos".to_string());
    usb_same.name = "MyOS".to_string();
    usb_same.version = Some("1.0".to_string());
    usb_same.bundled_mzd_boot_sha256 = Some(sha_b);
    usb_same.bundled_mzd_boot_version = Some("0.5.0".to_string());
    let mut st_diff = st_same.clone();
    st_diff.set_usb_bundles(vec![usb_same.clone()]);

    let mut st_first = st_same.clone();
    st_first.is_first_time_install = true;
    st_first.set_usb_bundles(vec![usb_same]);

    let mut c_same = Canvas::new();
    let mut c_diff = Canvas::new();
    let mut c_first = Canvas::new();
    render_menu(&st_same, &mut c_same);
    render_menu(&st_diff, &mut c_diff);
    render_menu(&st_first, &mut c_first);

    assert_ne!(c_same.pixels, c_diff.pixels);
    assert_ne!(c_same.pixels, c_first.pixels);
    assert_ne!(c_diff.pixels, c_first.pixels);

    // First-time ConfirmInstall renders distinct NA (~6 min) vs EU (~16 min) duration subtitles.
    let mut st_na = st_first.clone();
    st_na.first_install_est_mins = Some(6);
    let mut st_eu = st_first.clone();
    st_eu.first_install_est_mins = Some(16);
    let mut c_na = Canvas::new();
    let mut c_eu = Canvas::new();
    render_menu(&st_na, &mut c_na);
    render_menu(&st_eu, &mut c_eu);
    assert_ne!(c_first.pixels, c_na.pixels);
    assert_ne!(c_na.pixels, c_eu.pixels);

    // Vector right-arrow renders visible pixels cleanly on a blank canvas
    let mut c_arr = Canvas::new();
    let w = c_arr.draw_right_arrow(100, 120, COL_MUTED);
    assert_eq!(w, 16);
    assert!(c_arr.pixels.iter().filter(|&&p| p != COL_BG).count() > 30);

    // Main menu focused row renders inline muted version in COL_DISABLED (#52525B) on white bar
    let mut c_main = Canvas::new();
    let mut st_main = st_same;
    st_main.screen = Screen::Main { focus: 0 };
    render_menu(&st_main, &mut c_main);
    assert!(c_main.pixels.contains(&COL_FG));
    assert!(c_main.pixels.contains(&COL_DISABLED));
}

#[test]
fn polish_single_line_backup_notices_and_recovery_retry_version() {
    let callout_w = ROW_W - 2 * ROW_TEXT_PAD - 19; // 673 px inside 800x480
    for msg in [
        UNINSTALL_NEED_USB_TEXT,
        ScratchMedia::UsbDrive.ready_text(),
        ScratchMedia::SdCard.ready_text(),
    ] {
        let lines = wrap_lines(&INTER_REG_22, msg, callout_w);
        assert_eq!(
            lines.len(),
            1,
            "uninstall notice must fit cleanly on 1 line at 22 px Inter: {msg:?} -> {lines:?}"
        );
        assert!(
            Canvas::measure_text(&INTER_REG_22, msg) <= callout_w,
            "message exceeds callout width ({callout_w} px): {msg:?}"
        );
    }

    // Recovery `Retry Greenlight 0.4.0` renders inline muted version (differs from version-free)
    let mut st_rec_ver = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 12, true, true);
    st_rec_ver.installed_version = Some("0.4.0".to_string());
    st_rec_ver.screen = Screen::Recovery {
        focus: 1,
        countdown_s: 12,
        paused: true,
    };
    let mut st_rec_nover = st_rec_ver.clone();
    st_rec_nover.installed_version = None;
    let mut c_rec_ver = Canvas::new();
    let mut c_rec_nover = Canvas::new();
    render_menu(&st_rec_ver, &mut c_rec_ver);
    render_menu(&st_rec_nover, &mut c_rec_nover);
    assert_ne!(c_rec_ver.pixels, c_rec_nover.pixels);
    assert!(c_rec_ver.pixels.contains(&COL_DISABLED));
}

#[test]
fn polish_confirm_install_exit_cancel_and_restore_factory_subtitles() {
    // ConfirmInstall renders distinct `Exit` (ExitToCaller) vs `Cancel` (MainWithUsb) labels
    let mut st_ci_exit = MenuState::new_main(
        "v0.4.0",
        Some("Greenlight"),
        Some(sample_render_usb("greenlight", "Greenlight", Some("2.0.0"))),
        true,
        true,
    );
    st_ci_exit.is_first_time_install = true;
    st_ci_exit.screen = Screen::ConfirmInstall {
        focus: 0,
        return_to: ReturnScreen::ExitToCaller,
    };
    let mut st_ci_cancel = st_ci_exit.clone();
    st_ci_cancel.screen = Screen::ConfirmInstall {
        focus: 0,
        return_to: ReturnScreen::MainWithUsb,
    };
    let mut c_ci_exit = Canvas::new();
    let mut c_ci_cancel = Canvas::new();
    render_menu(&st_ci_exit, &mut c_ci_exit);
    render_menu(&st_ci_cancel, &mut c_ci_cancel);
    assert_ne!(c_ci_exit.pixels, c_ci_cancel.pixels);

    // Restore Factory subtitle covers versioned, unversioned, and empty-slot installs
    let mut st_u_ver = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    st_u_ver.installed_version = Some("0.4.0".to_string());
    st_u_ver.screen = Screen::ConfirmUninstall {
        focus: 0,
        return_to: ReturnScreen::Main,
    };
    assert_eq!(
        format_restore_factory_subtitle(&st_u_ver),
        "Removes Greenlight 0.4.0 and mzd-boot."
    );
    let mut st_u_nover = st_u_ver.clone();
    st_u_nover.installed_version = None;
    assert_eq!(
        format_restore_factory_subtitle(&st_u_nover),
        "Removes Greenlight and mzd-boot."
    );
    let mut st_u_empty = st_u_nover.clone();
    st_u_empty.is_first_time_install = true;
    assert_eq!(
        format_restore_factory_subtitle(&st_u_empty),
        "Restores factory Mazda Connect."
    );
    let mut c_u_ver = Canvas::new();
    let mut c_u_nover = Canvas::new();
    render_menu(&st_u_ver, &mut c_u_ver);
    render_menu(&st_u_nover, &mut c_u_nover);
    assert_ne!(c_u_ver.pixels, c_u_nover.pixels);

    // First-time Install Confirm `Install Greenlight 0.5.0?` vs versionless `Install <unnamed>?`
    let usb_ver = sample_render_usb("greenlight", "Greenlight", Some("0.5.0"));
    let mut st_f_ver = MenuState::new_main("v0.4.0", None, Some(usb_ver.clone()), true, true);
    st_f_ver.is_first_time_install = true;
    st_f_ver.screen = Screen::ConfirmInstall {
        focus: 0,
        return_to: ReturnScreen::MainWithUsb,
    };
    let mut usb_unnamed = usb_ver;
    usb_unnamed.name = "<unnamed>".to_string();
    usb_unnamed.version = None;
    let mut st_f_unnamed = st_f_ver.clone();
    st_f_unnamed.set_usb_bundles(vec![usb_unnamed]);
    let mut c_f_ver = Canvas::new();
    let mut c_f_unnamed = Canvas::new();
    render_menu(&st_f_ver, &mut c_f_ver);
    render_menu(&st_f_unnamed, &mut c_f_unnamed);
    assert_ne!(c_f_ver.pixels, c_f_unnamed.pixels);
}

#[test]
fn notices_and_error_copy_use_supported_atlas_glyphs_and_fit_single_line() {
    let notice_max_w = ROW_W - 2 * ROW_TEXT_PAD; // 692 px inside 800x480
    let prompt_install_3s = CompleteKind::Install.prompt_text(false, Some(3));
    let prompt_install_ok = CompleteKind::Install.prompt_text(false, None);
    let prompt_update_1s = CompleteKind::Update.prompt_text(false, Some(1));
    let prompt_restore_plugged = CompleteKind::Restore.prompt_text(false, None);
    let prompt_restore_removed = CompleteKind::Restore.prompt_text(true, None);
    let single_line_notices = [
        UNINSTALL_NEED_USB_TEXT,
        ScratchMedia::UsbDrive.ready_text(),
        ScratchMedia::SdCard.ready_text(),
        ScratchIssue::ExfatSd.guidance_text(),
        ScratchIssue::NtfsSd.guidance_text(),
        ScratchIssue::UnformattedSd.guidance_text(),
        ScratchIssue::InsufficientSpaceSd.guidance_text(),
        ScratchIssue::ReadOnlySd.guidance_text(),
        prompt_install_3s.as_str(),
        prompt_install_ok.as_str(),
        prompt_update_1s.as_str(),
        prompt_restore_plugged.as_str(),
        prompt_restore_removed.as_str(),
        "Could not save default.",
    ];
    for msg in single_line_notices {
        for ch in msg.chars() {
            let cp = ch as u32;
            assert!(
                (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                "unsupported Inter atlas glyph U+{cp:04X} ({ch:?}) in {msg:?}"
            );
        }
        let lines = wrap_lines(&INTER_REG_22, msg, notice_max_w);
        assert_eq!(
            lines.len(),
            1,
            "notice must fit cleanly on 1 line ({notice_max_w} px): {msg:?} -> {lines:?}"
        );
    }

    for kind in [
        ErrorScreenKind::InstallFailedPreWrite {
            code: "E-INS-PREFLIGHT",
            detail: "preflight failed".to_string(),
        },
        ErrorScreenKind::UpdateFailedPreWrite {
            code: "E-UPD-ROOTFS",
            detail: "bundle initramfs is gzip".to_string(),
        },
        ErrorScreenKind::RestoreFailedPreWrite {
            code: "E-RST-SCRATCH",
            detail: "scratch mount failed".to_string(),
        },
        ErrorScreenKind::RecoverySafeToResume {
            code: "E-INS-EXEC",
            detail: "interrupted during copy".to_string(),
        },
        ErrorScreenKind::LowBatteryPreWrite {
            code: "E-BATT-LOW",
            detail: "battery 10.6 V below 11.0 V".to_string(),
        },
        ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
    ] {
        for txt in [kind.title(), kind.body()] {
            for ch in txt.chars() {
                let cp = ch as u32;
                assert!(
                    (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                    "unsupported glyph U+{cp:04X} in error text {txt:?}"
                );
            }
            assert!(!txt.contains(" OS"), "avoid jargon 'OS' in {txt:?}");
        }
    }
}

#[test]
fn complete_error_and_progress_screens_render_expected_semantic_colors() {
    let mut c_restore_plugged = Canvas::new();
    let mut c_restore_removed = Canvas::new();
    let mut c_install_auto = Canvas::new();
    let mut c_update_auto = Canvas::new();
    render_menu(
        &MenuState::new_complete("v0.4.0", CompleteKind::Restore, false),
        &mut c_restore_plugged,
    );
    render_menu(
        &MenuState::new_complete("v0.4.0", CompleteKind::Restore, true),
        &mut c_restore_removed,
    );
    render_menu(
        &MenuState::new_complete("v0.4.0", CompleteKind::Install, false),
        &mut c_install_auto,
    );
    render_menu(
        &MenuState::new_complete("v0.4.0", CompleteKind::Update, false),
        &mut c_update_auto,
    );
    assert_ne!(c_restore_plugged.pixels, c_restore_removed.pixels);
    assert_ne!(c_install_auto.pixels, c_update_auto.pixels);
    assert!(
        c_restore_plugged.pixels.contains(&COL_AMBER),
        "ActionComplete(Restore) while USB/SD still plugged MUST highlight prompt in COL_AMBER"
    );
    assert!(
        !c_restore_removed.pixels.contains(&COL_AMBER),
        "ActionComplete(Restore) after removal MUST snap prompt to calm white (no amber)"
    );
    assert!(
        !c_install_auto.pixels.contains(&COL_AMBER),
        "ActionComplete(Install) auto-restart MUST NOT show amber unplug warning"
    );
    assert!(
        !c_update_auto.pixels.contains(&COL_AMBER),
        "ActionComplete(Update) auto-restart MUST NOT show amber unplug warning"
    );
    assert!(c_restore_plugged.pixels.contains(&COL_FG));

    let mut ce1 = Canvas::new();
    let mut ce2 = Canvas::new();
    render_menu(
        &MenuState::new_error(
            "v0.4.0",
            ErrorScreenKind::InstallFailedPreWrite {
                code: "E-INS-ROOTFS",
                detail: "initramfs missing zstd magic".to_string(),
            },
            true,
        ),
        &mut ce1,
    );
    render_menu(
        &MenuState::new_error(
            "v0.4.0",
            ErrorScreenKind::RecoverySafeToResume {
                code: "E-INS-EXEC",
                detail: "copy interrupted".to_string(),
            },
            false,
        ),
        &mut ce2,
    );
    assert!(ce1.pixels.contains(&COL_AMBER));
    assert_ne!(ce1.pixels, ce2.pixels);

    // Progress 0% leaves track cleanly empty vs 50% fill
    let mut cp0 = Canvas::new();
    let mut cp50 = Canvas::new();
    let mut sp = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
    sp.screen = Screen::Progress {
        kind: ProgressKind::Uninstalling,
        step_idx: 0,
        pct_override: Some(0),
        eta_secs_override: None,
    };
    render_menu(&sp, &mut cp0);
    sp.screen = Screen::Progress {
        kind: ProgressKind::Uninstalling,
        step_idx: 1,
        pct_override: Some(50),
        eta_secs_override: Some(90),
    };
    render_menu(&sp, &mut cp50);
    assert_ne!(cp0.pixels, cp50.pixels);
}

#[test]
fn standalone_progress_and_tip_rotation_render_distinctly_and_suppress_on_restore() {
    let sample_tips: Vec<String> = vec![
        "Dual-boot anytime: hold Back at boot, or switch in Settings.".to_string(),
        "Restore to stock removes everything like it was never there.".to_string(),
        "Touchscreen unlocked, right alongside the Commander knob.".to_string(),
        "Wireless CarPlay on stock hardware. No dongles or hub swap.".to_string(),
    ];
    let p0 = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Installing,
        os_name: "Greenlight 2.0.0",
        transition: None,
        pct: 0,
        step_label: "Preparing",
        eta_label: None,
        multi_minute_p1_copy: true,
        done: false,
        tip: Some(sample_tips[0].as_str()),
        version: "v0.4.0",
    });
    let p50 = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Installing,
        os_name: "Greenlight 2.0.0",
        transition: None,
        pct: 50,
        step_label: "Backing up Mazda resources",
        eta_label: Some("About 3 min remaining"),
        multi_minute_p1_copy: true,
        done: false,
        tip: Some(sample_tips[1].as_str()),
        version: "v0.4.0",
    });
    let p_fast = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Uninstalling,
        os_name: "Greenlight",
        transition: None,
        pct: 64,
        step_label: "Restoring",
        eta_label: None,
        multi_minute_p1_copy: false,
        done: false,
        tip: None,
        version: "v0.4.0",
    });
    assert_eq!(p0.pixels.len(), SCREEN_PIXELS);
    assert!(p0.pixels.contains(&COL_FG));
    assert!(p0.pixels.contains(&COL_AMBER));
    assert_ne!(p0.pixels, p50.pixels);
    assert_ne!(p50.pixels, p_fast.pixels);
}

#[test]
fn standalone_progress_tip_rotation_bounds_and_restore_suppression() {
    let sample_tips: Vec<String> = vec![
        "Dual-boot anytime: hold Back at boot, or switch in Settings.".to_string(),
        "Restore to stock removes everything like it was never there.".to_string(),
        "Touchscreen unlocked, right alongside the Commander knob.".to_string(),
        "Wireless CarPlay on stock hardware. No dongles or hub swap.".to_string(),
    ];

    for tip in &sample_tips {
        for ch in tip.chars() {
            let cp = ch as u32;
            assert!(
                (0x20..=0x7e).contains(&cp),
                "non-ASCII glyph U+{cp:04X} ({ch:?}) in install tip {tip:?}"
            );
        }
        let w = Canvas::measure_text(&INTER_REG_22, tip);
        assert!(
            w <= ROW_W,
            "install tip exceeds {ROW_W} px ({w} px): {tip:?}"
        );
    }
    assert_eq!(select_install_progress_tip(&[], 0), None);
    assert_eq!(
        select_install_progress_tip(&sample_tips, 0),
        Some((0, sample_tips[0].as_str()))
    );
    assert_eq!(
        select_install_progress_tip(&sample_tips, 14),
        Some((0, sample_tips[0].as_str()))
    );
    assert_eq!(
        select_install_progress_tip(&sample_tips, 15),
        Some((1, sample_tips[1].as_str()))
    );
    assert_eq!(
        select_install_progress_tip(&sample_tips, 45),
        Some((3, sample_tips[3].as_str()))
    );
    assert_eq!(
        select_install_progress_tip(&sample_tips, 60),
        Some((0, sample_tips[0].as_str()))
    );

    let p_inst_notip = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Installing,
        os_name: "Greenlight 2.0.0",
        transition: None,
        pct: 25,
        step_label: "Backing up Mazda resources",
        eta_label: None,
        multi_minute_p1_copy: true,
        done: false,
        tip: None,
        version: "v0.4.0",
    });
    let p_inst_tip = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Installing,
        os_name: "Greenlight 2.0.0",
        transition: None,
        pct: 25,
        step_label: "Backing up Mazda resources",
        eta_label: None,
        multi_minute_p1_copy: true,
        done: false,
        tip: Some(sample_tips[2].as_str()),
        version: "v0.4.0",
    });
    assert_ne!(p_inst_notip.pixels, p_inst_tip.pixels);

    let p_uninst_notip = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Uninstalling,
        os_name: "Greenlight",
        transition: None,
        pct: 25,
        step_label: "Restoring Mazda resources",
        eta_label: None,
        multi_minute_p1_copy: true,
        done: false,
        tip: None,
        version: "v0.4.0",
    });
    let p_uninst_suppressed = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Uninstalling,
        os_name: "Greenlight",
        transition: None,
        pct: 25,
        step_label: "Restoring Mazda resources",
        eta_label: None,
        multi_minute_p1_copy: true,
        done: false,
        tip: Some(sample_tips[0].as_str()),
        version: "v0.4.0",
    });
    assert_eq!(
        p_uninst_notip.pixels, p_uninst_suppressed.pixels,
        "tips MUST be suppressed during Restore Factory"
    );
}

#[test]
fn standalone_status_complete_and_error_helpers_render_distinctly() {
    let status = render_standalone_status("Starting Greenlight...", None, "v0.4.0");
    assert_eq!(status.pixels.len(), SCREEN_PIXELS);
    assert!(status.pixels.contains(&COL_FG));

    let c_inst = render_standalone_complete(CompleteKind::Install, false, Some(3), "v0.4.0");
    let c_upd = render_standalone_complete(CompleteKind::Update, false, Some(2), "v0.4.0");
    let c_rest = render_standalone_complete(CompleteKind::Restore, false, None, "v0.4.0");
    let c_rem = render_standalone_complete(CompleteKind::Restore, true, None, "v0.4.0");
    assert!(!c_inst.pixels.contains(&COL_AMBER));
    assert!(!c_upd.pixels.contains(&COL_AMBER));
    assert!(c_rest.pixels.contains(&COL_AMBER));
    assert!(!c_rem.pixels.contains(&COL_AMBER));
    assert_ne!(c_inst.pixels, c_upd.pixels);
    assert_ne!(c_inst.pixels, c_rest.pixels);
    assert_ne!(c_rest.pixels, c_rem.pixels);

    let err = render_standalone_error(&StandaloneErrorFrame {
        title: "Install Interrupted",
        reassurance: "Your backup is safe on the USB drive.",
        detail: "Leave the USB drive plugged in and restart to resume automatically.",
        button_label: "Restart",
        version: "v0.4.0",
    });
    assert_eq!(err.pixels.len(), SCREEN_PIXELS);
    assert!(err.pixels.contains(&COL_AMBER));
    assert!(err.pixels.contains(&COL_FG));
}

fn make_upgrade_test_usb(
    id: &str,
    name: &str,
    ver: &str,
    rf_sha: &str,
    mb_sha: &str,
) -> UsbBundleInfo {
    let mut u = sample_render_usb(id, name, Some(ver));
    u.initramfs_sha256 = Some(rf_sha.to_string());
    u.bundled_mzd_boot_sha256 = Some(mb_sha.to_string());
    u.bundled_mzd_boot_version = Some("2.0.0".to_string());
    u
}

fn make_upgrade_confirm_state(usb: UsbBundleInfo, sha_old: &str, mb_sha: &str) -> MenuState {
    let mut st = MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb), true, true);
    st.installed_id = Some("greenlight".to_string());
    st.installed_version = Some("2.0.0".to_string());
    st.installed_rootfs_sha256 = Some(sha_old.to_string());
    st.installed_mzd_boot_sha256 = Some(mb_sha.to_string());
    st.screen = Screen::ConfirmInstall {
        focus: 1,
        return_to: ReturnScreen::MainWithUsb,
    };
    st
}

#[test]
fn upgrade_vs_install_confirm_and_popup_render_distinct_sha_and_wording() {
    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));
    let mb_a = "a".repeat(64);
    let mb_b = "b".repeat(64);

    for txt in [
        "Upgrade",
        "Upgrading",
        "Upgrade Greenlight",
        "Upgrading Greenlight",
        "Install",
        "Installing",
        "Installing OtherOS",
        "fe329cde",
        "aab38211",
        "aab38211  \u{00b7}  mzd-boot 2.1.0",
    ] {
        for ch in txt.chars() {
            let cp = ch as u32;
            assert!(
                (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                "unsupported Inter atlas glyph U+{cp:04X} ({ch:?}) in {txt:?}"
            );
        }
    }

    let mut st_first = MenuState::new_main(
        "v2.0.0",
        None,
        Some(make_upgrade_test_usb(
            "greenlight",
            "Greenlight",
            "2.0.0",
            &sha_new,
            &mb_a,
        )),
        true,
        false,
    );
    st_first.is_first_time_install = true;
    st_first.screen = Screen::ConfirmInstall {
        focus: 1,
        return_to: ReturnScreen::ExitToCaller,
    };

    let st_swap = make_upgrade_confirm_state(
        make_upgrade_test_usb("otheros", "OtherOS", "1.0.0", &sha_new, &mb_a),
        &sha_old,
        &mb_a,
    );
    let st_rel = make_upgrade_confirm_state(
        make_upgrade_test_usb("greenlight", "Greenlight", "2.1.0", &sha_new, &mb_a),
        &sha_old,
        &mb_a,
    );
    let st_dev = make_upgrade_confirm_state(
        make_upgrade_test_usb("greenlight", "Greenlight", "2.0.0", &sha_new, &mb_a),
        &sha_old,
        &mb_a,
    );

    let mut st_dev_nosha = st_dev.clone();
    st_dev_nosha.installed_rootfs_sha256 = None;

    let mut st_dev_mb = st_dev.clone();
    st_dev_mb.usb_bundles[0].bundled_mzd_boot_sha256 = Some(mb_b);
    st_dev_mb.usb_bundles[0].bundled_mzd_boot_version = Some("2.1.0".to_string());

    let render = |st: &MenuState| {
        let mut c = Canvas::new();
        render_menu(st, &mut c);
        c.pixels
    };
    let p_first = render(&st_first);
    let p_swap = render(&st_swap);
    let p_rel = render(&st_rel);
    let p_dev = render(&st_dev);
    assert_ne!(p_first, p_swap);
    assert_ne!(p_swap, p_rel);
    assert_ne!(p_rel, p_dev);
    assert_ne!(p_dev, render(&st_dev_nosha));
    assert_ne!(p_dev, render(&st_dev_mb));

    // MainWithUsb & ParkedPopup show distinct "Upgrade" vs "Install" rows
    let mut st_usb_upg = st_rel.clone();
    st_usb_upg.screen = Screen::MainWithUsb { focus: 4 };
    let mut st_usb_inst = st_rel;
    st_usb_inst.usb_bundles[0].id = Some("otheros".to_string());
    st_usb_inst.screen = Screen::MainWithUsb { focus: 4 };
    assert_ne!(render(&st_usb_upg), render(&st_usb_inst));

    let mut st_pop_upg = st_usb_upg;
    st_pop_upg.screen = Screen::ParkedPopup { focus: 2 };
    let mut st_pop_inst = st_usb_inst;
    st_pop_inst.screen = Screen::ParkedPopup { focus: 2 };
    assert_ne!(render(&st_pop_upg), render(&st_pop_inst));
}

#[test]
fn progress_and_standalone_upgrade_sha_transitions_render_distinctly() {
    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));
    let mut usb_rel = sample_render_usb("greenlight", "Greenlight", Some("2.1.0"));
    usb_rel.initramfs_sha256 = Some(sha_new.clone());
    let mut usb_dev = sample_render_usb("greenlight", "Greenlight", Some("2.0.0"));
    usb_dev.initramfs_sha256 = Some(sha_new);

    let mut st_prog_rel =
        MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_rel), true, true);
    st_prog_rel.installed_id = Some("greenlight".to_string());
    st_prog_rel.installed_version = Some("2.0.0".to_string());
    st_prog_rel.installed_rootfs_sha256 = Some(sha_old.clone());
    st_prog_rel.screen = Screen::Progress {
        kind: ProgressKind::Upgrading,
        step_idx: 1,
        pct_override: Some(42),
        eta_secs_override: None,
    };

    let mut st_prog_dev =
        MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_dev), true, true);
    st_prog_dev.installed_id = Some("greenlight".to_string());
    st_prog_dev.installed_version = Some("2.0.0".to_string());
    st_prog_dev.installed_rootfs_sha256 = Some(sha_old);
    st_prog_dev.screen = Screen::Progress {
        kind: ProgressKind::Upgrading,
        step_idx: 1,
        pct_override: Some(42),
        eta_secs_override: None,
    };

    let mut st_prog_inst = st_prog_dev.clone();
    st_prog_inst.screen = Screen::Progress {
        kind: ProgressKind::Installing,
        step_idx: 1,
        pct_override: Some(42),
        eta_secs_override: None,
    };

    let mut c_pr = Canvas::new();
    let mut c_pd = Canvas::new();
    let mut c_pi = Canvas::new();
    render_menu(&st_prog_rel, &mut c_pr);
    render_menu(&st_prog_dev, &mut c_pd);
    render_menu(&st_prog_inst, &mut c_pi);
    assert_ne!(c_pr.pixels, c_pd.pixels);
    assert_ne!(c_pd.pixels, c_pi.pixels);
    assert_ne!(c_pr.pixels, c_pi.pixels);

    let s_inst = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Installing,
        os_name: "Greenlight 2.0.0",
        transition: None,
        pct: 50,
        step_label: "Installing",
        eta_label: Some("Less than 1 min remaining"),
        multi_minute_p1_copy: false,
        done: false,
        tip: None,
        version: "v2.0.0",
    });
    let s_upg_ver = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Upgrading,
        os_name: "Greenlight 2.1.0",
        transition: None,
        pct: 50,
        step_label: "Upgrading",
        eta_label: Some("Less than 1 min remaining"),
        multi_minute_p1_copy: false,
        done: false,
        tip: None,
        version: "v2.0.0",
    });
    let s_upg_sha = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Upgrading,
        os_name: "Greenlight 2.0.0",
        transition: Some(("fe329cde", "aab38211")),
        pct: 50,
        step_label: "Upgrading",
        eta_label: Some("Less than 1 min remaining"),
        multi_minute_p1_copy: false,
        done: false,
        tip: None,
        version: "v2.0.0",
    });
    let s_upg_long = render_standalone_progress(&StandaloneProgressFrame {
        kind: ProgressKind::Upgrading,
        os_name: "VeryLongCustomAutomotiveOsName32 2.0.0",
        transition: Some(("fe329cde", "aab38211")),
        pct: 50,
        step_label: "Upgrading",
        eta_label: None,
        multi_minute_p1_copy: false,
        done: false,
        tip: None,
        version: "v2.0.0",
    });
    assert_ne!(s_inst.pixels, s_upg_ver.pixels);
    assert_ne!(s_upg_ver.pixels, s_upg_sha.pixels);
    assert_ne!(s_inst.pixels, s_upg_sha.pixels);
    assert!(s_upg_sha.pixels.contains(&COL_FG));
    assert!(s_upg_sha.pixels.contains(&COL_AMBER));
    assert!(s_upg_long.pixels.contains(&COL_FG));
}

#[test]
fn main_and_main_with_usb_keep_core_rows_pixel_anchored_without_status_overlap() {
    let usb = sample_render_usb("greenlight", "Greenlight", Some("2.1.0"));
    for (allow_uninstall, core_rows, core_bottom_y) in [(true, 3usize, 244usize), (false, 2, 181)] {
        for focus in 0..core_rows {
            let mut st_main =
                MenuState::new_main("v0.4.7", Some("Greenlight"), None, true, allow_uninstall);
            st_main.installed_id = Some("greenlight".to_string());
            st_main.installed_version = Some("2.0.0".to_string());
            st_main.screen = Screen::Main { focus };

            let mut st_usb = st_main.clone();
            st_usb.set_usb_bundles(vec![usb.clone()]);
            st_usb.screen = Screen::MainWithUsb { focus };

            let mut c_main = Canvas::new();
            let mut c_usb = Canvas::new();
            render_menu(&st_main, &mut c_main);
            render_menu(&st_usb, &mut c_usb);

            let top_slice_len = core_bottom_y * SCREEN_W;
            assert_eq!(
                c_main.pixels[..top_slice_len],
                c_usb.pixels[..top_slice_len],
                "core rows (y < {core_bottom_y}) must remain bit-for-bit anchored on USB arrival (allow_uninstall={allow_uninstall}, focus={focus})"
            );
            assert_ne!(
                c_main.pixels[top_slice_len..],
                c_usb.pixels[top_slice_len..],
                "appended USB section must render below y={core_bottom_y}"
            );
        }
    }

    // With all 5 rows + transient amber status_notice visible, row 4 (y=331..383) and
    // status_notice (y=388..416) remain cleanly separated at y=383..388.
    let mut st_full = MenuState::new_main("v0.4.7", Some("Greenlight"), Some(usb), true, true);
    st_full.installed_id = Some("greenlight".to_string());
    st_full.installed_version = Some("2.0.0".to_string());
    st_full.status_notice = Some("Could not save default.".to_string());
    st_full.screen = Screen::MainWithUsb { focus: 4 };
    let mut c_full = Canvas::new();
    render_menu(&st_full, &mut c_full);
    assert!(c_full.pixels.contains(&COL_AMBER));
    for y in 383..388 {
        let row = &c_full.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
        assert!(
            row.iter().all(|&p| p == COL_BG),
            "expected clean background gap between row 4 and status_notice at y={y}"
        );
    }
}

#[test]
fn error_screen_renders_code_and_wrapped_clipped_detail_without_footer_overlap() {
    let long_detail = format!(
        "remount(/tmp/mzd-p3, rw=true) failed: {} extra_tail_words_to_force_ellipsis_clipping",
        "very_long_unbroken_token_0123456789abcdef_".repeat(8)
    );
    let st_with_detail = MenuState::new_error(
        "v0.4.9",
        ErrorScreenKind::UpdateFailedPreWrite {
            code: "E-UPD-P3RW",
            detail: long_detail,
        },
        true,
    );
    let st_empty_detail = MenuState::new_error(
        "v0.4.9",
        ErrorScreenKind::UpdateFailedPreWrite {
            code: "E-UPD-P3RW",
            detail: String::new(),
        },
        true,
    );
    let mut c_detail = Canvas::new();
    let mut c_empty = Canvas::new();
    render_menu(&st_with_detail, &mut c_detail);
    render_menu(&st_empty_detail, &mut c_empty);

    assert_ne!(
        c_detail.pixels, c_empty.pixels,
        "non-empty error detail must render visible pixels"
    );
    assert!(c_detail.pixels.contains(&COL_AMBER));
    assert!(c_detail.pixels.contains(&COL_FG));

    // Header border ends at y=55 (HEADER_H=56); top margin of body must stay clean background.
    for y in 57..62 {
        let row = &c_detail.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
        assert!(
            row.iter().all(|&p| p == COL_BG),
            "error title bled into top header margin at y={y}"
        );
    }
    // Locate the focused white action button bar (contiguous COL_FG across PAD_X+16..PAD_X+ROW_W-16)
    // and assert a clean >= 12 px background gap above it and clean separation above FOOTER_Y (424).
    let btn_top = ((BODY_Y as usize)..(FOOTER_Y as usize))
        .find(|&y| {
            let row = &c_detail.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
            row[(PAD_X as usize + 16)..(PAD_X as usize + ROW_W as usize - 16)]
                .iter()
                .all(|&p| p == COL_FG)
        })
        .expect("focused error button bar must be visible inside body");
    assert!(btn_top >= BODY_Y as usize + 60);
    for y in (btn_top - 12)..btn_top {
        let row = &c_detail.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
        assert!(
            row.iter().all(|&p| p == COL_BG),
            "error detail collided with action button at y={y} (btn_top={btn_top})"
        );
    }
    for y in (FOOTER_Y as usize - 6)..(FOOTER_Y as usize) {
        let row = &c_detail.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
        assert!(
            row.iter().all(|&p| p == COL_BG),
            "error button bled into footer border gap at y={y}"
        );
    }
}

#[test]
fn usb_picker_renders_distinct_intents_and_scroll_window_cleanly() {
    use crate::state::UsbPickerIntent;

    let bundles: Vec<UsbBundleInfo> = (1..=7)
        .map(|i| sample_render_usb(&format!("os{i}"), &format!("BundleOS {i}"), Some("1.0")))
        .collect();
    let mut st =
        MenuState::new_main_with_bundles("v0.6.0", Some("Greenlight"), bundles, true, true);

    st.screen = Screen::UsbPicker {
        focus: 0,
        intent: UsbPickerIntent::Try,
        return_to: ReturnScreen::MainWithUsb,
    };
    let mut c_try_0 = Canvas::new();
    render_menu(&st, &mut c_try_0);

    st.screen = Screen::UsbPicker {
        focus: 6,
        intent: UsbPickerIntent::Try,
        return_to: ReturnScreen::MainWithUsb,
    };
    let mut c_try_6 = Canvas::new();
    render_menu(&st, &mut c_try_6);

    st.screen = Screen::UsbPicker {
        focus: 0,
        intent: UsbPickerIntent::Install,
        return_to: ReturnScreen::MainWithUsb,
    };
    let mut c_inst_0 = Canvas::new();
    render_menu(&st, &mut c_inst_0);

    assert_ne!(c_try_0.pixels, c_try_6.pixels);
    assert_ne!(c_try_0.pixels, c_inst_0.pixels);
    // Ensure scrolled list never bleeds into the footer border row.
    for y in (FOOTER_Y as usize - 4)..(FOOTER_Y as usize) {
        let row = &c_try_6.pixels[y * SCREEN_W..(y + 1) * SCREEN_W];
        assert!(
            row.iter().all(|&p| p == COL_BG),
            "picker bled into footer at y={y}"
        );
    }
}
