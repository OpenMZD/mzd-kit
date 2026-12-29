// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `HwPrefs` atomic serialization, bounds sanitization, HUD fields, and coalescing writer.

use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn hw_prefs_roundtrip_atomic_save() {
    let dir = std::env::temp_dir().join(format!("mzd-hwprefs-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("hw-prefs.cfg");

    let mut prefs = HwPrefs {
        night_mode: NightModePolicy::Night,
        day_pct: 72,
        night_pct: 30,
        night_trim_step: Some(-2),
        screen_off_timeout_s: 30,
        wake_for_nav: false,
        media_vol: 31,
        nav_vol: 25,
        call_vol: 40,
        music_muted: true,
        camera_ever_detected: true,
        camera_mode: CameraMode::Auto,
        hud_equipped: Some(true),
        ieloop_equipped: Some(true),
        hud_active: Some(true),
        hud_auto_brightness: Some(false),
        hud_brightness: Some(-10),
        hud_calibration: Some(1),
        hud_height: Some(5),
        ..HwPrefs::default()
    };
    prefs.eq.insert(AudioEqParam::Bass, -3);
    prefs.eq.insert(AudioEqParam::Centerpoint, 1);

    prefs.save_file_atomic(&path).expect("atomic save");
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let loaded = HwPrefs::load_file(&path, 63).expect("load");
    assert_eq!(loaded, prefs);
    assert_eq!(
        loaded.hud_settings_prefs(),
        PersistedHudPrefs {
            active: Some(true),
            auto_brightness: Some(false),
            brightness: Some(-10),
            calibration: Some(1),
            height: Some(5),
        }
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hw_prefs_decodes_legacy_and_sanitizes_corrupt_values() {
    let legacy = HwPrefs::decode("version=1\nday_pct=70\n", 63);
    assert!(!legacy.camera_ever_detected);
    assert_eq!(legacy.hud_equipped, None);
    assert_eq!(legacy.ieloop_equipped, None);
    assert!(legacy.hud_settings_prefs().is_empty());
    assert_eq!(legacy.day_pct, 70);

    let no_hud = HwPrefs::decode(
        "version=1\nhud_equipped=0\nieloop_equipped=false\nhud_active=0\nhud_auto_brightness=true\n",
        63,
    );
    assert_eq!(
        (
            no_hud.hud_equipped,
            no_hud.ieloop_equipped,
            no_hud.hud_active,
            no_hud.hud_auto_brightness,
        ),
        (Some(false), Some(false), Some(false), Some(true))
    );

    let unk_hud = HwPrefs::decode(
        "version=1\nhud_equipped=none\nieloop_equipped=none\nhud_brightness=none\nhud_calibration=none\nhud_height=none\n",
        63,
    );
    assert_eq!(
        (unk_hud.hud_equipped, unk_hud.ieloop_equipped),
        (None, None)
    );
    assert!(unk_hud.hud_settings_prefs().is_empty());

    let corrupt = HwPrefs::decode(
        "night_trim=-99\nday_pct=250\nscreen_off_timeout=45\nmedia_vol=99\nnav_vol=0\neq_bass=42\n\
         hud_brightness=-99\nhud_calibration=7\nhud_height=40\n",
        63,
    );
    assert_eq!(
        (
            corrupt.night_trim_step,
            corrupt.day_pct,
            corrupt.screen_off_timeout_s,
            corrupt.media_vol,
            corrupt.nav_vol,
            corrupt.eq.get(&AudioEqParam::Bass).copied(),
        ),
        (Some(-5), 100, 45, 63, PROMPT_MIN_VOLUME, Some(6))
    );
    assert_eq!(
        (
            corrupt.hud_brightness,
            corrupt.hud_calibration,
            corrupt.hud_height,
        ),
        (Some(-20), Some(2), Some(13))
    );

    let bad = HwPrefs::decode(
        "screen_off_timeout=999999\nhud_brightness=bogus\nhud_active=bogus\n",
        63,
    );
    assert_eq!(
        (bad.screen_off_timeout_s, bad.hud_brightness, bad.hud_active),
        (0, None, None)
    );

    // Invalid camera_mode falls back cleanly to Standard without clobbering other prefs.
    let bad_cam = HwPrefs::decode(
        "version=1\nday_pct=85\ncamera_mode=bogus_60p\nmedia_vol=33\ncamera_ever_detected=1\nhud_equipped=1\n",
        63,
    );
    assert_eq!(bad_cam.camera_mode, CameraMode::Standard);
    assert_eq!(bad_cam.day_pct, 85);
    assert_eq!(bad_cam.media_vol, 33);
    assert!(bad_cam.camera_ever_detected);
    assert_eq!(bad_cam.hud_equipped, Some(true));

    assert_eq!(
        HwPrefs::decode("camera_mode=standard\n", 63).camera_mode,
        CameraMode::Standard
    );
    assert_eq!(
        HwPrefs::decode("camera_mode=progressive\n", 63).camera_mode,
        CameraMode::Progressive
    );
    assert_eq!(
        HwPrefs::decode("camera_mode=auto\n", 63).camera_mode,
        CameraMode::Auto
    );
}

#[test]
fn async_hw_prefs_writer_coalesces_burst_flushes_durably_and_rejects_symlink_parent() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!("mzd-async-prefs-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let real_dir = base.join("system");
    fs::create_dir_all(&real_dir).unwrap();
    let path = real_dir.join("hw-prefs.cfg");

    // Rapid burst of 20 volume detents coalesces onto background mzd-prefs writer;
    // flush_blocking() guarantees the latest snapshot is durably on disk.
    let mut writer = AsyncHwPrefsWriter::new();
    for vol in 23..=42u8 {
        let prefs = HwPrefs {
            media_vol: vol,
            day_pct: 80,
            hud_brightness: Some(-8),
            ..HwPrefs::default()
        };
        writer.submit(path.clone(), prefs);
    }
    writer.flush_blocking();
    let loaded = HwPrefs::load_file(&path, 63).expect("load coalesced prefs");
    assert_eq!(loaded.media_vol, 42);
    assert_eq!(loaded.day_pct, 80);
    assert_eq!(loaded.hud_brightness, Some(-8));
    drop(writer);

    // Symlinked parent directory fails closed BEFORE writing or touching target.
    let sym_parent = base.join("sym-system");
    symlink(&real_dir, &sym_parent).unwrap();
    let err = HwPrefs::default()
        .save_file_atomic(&sym_parent.join("must-not-exist.cfg"))
        .unwrap_err();
    assert!(
        err.raw_os_error() == Some(libc::ELOOP) || err.kind() == io::ErrorKind::InvalidInput,
        "expected ELOOP/InvalidInput on symlink parent, got {err:?}"
    );
    assert!(
        !real_dir.join("must-not-exist.cfg").exists(),
        "symlinked parent must be rejected BEFORE creating any file"
    );

    let _ = fs::remove_dir_all(&base);
}
