// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency atomic Layer-1 hardware preference persistence (`hw-prefs.cfg`).
//!
//! Persists single-owner Mazda hardware policies (`night_mode`, `day_pct`, `night_pct`,
//! `night_trim`, `screen_off_timeout`, `wake_for_nav`, per-stream volume, `music_muted`, EQ,
//! equipment flags, and volatile `0x0133` ADD HUD settings) using a flat `key=value` file written
//! atomically via `O_CREAT | O_EXCL | O_NOFOLLOW` (`0600`) + `fsync` + `rename` + parent dir
//! `fsync`. ZERO `serde`/`serde_json`.

#[cfg(test)]
mod tests;

use crate::settings::PersistedHudPrefs;
use mzd_protocol::{
    AudioEqParam, CameraMode, NightModePolicy, BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN,
    PROMPT_MIN_VOLUME,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

/// Hard size cap when reading `hw-prefs.cfg` (`16 KiB` — protects against malformed files).
const MAX_PREFS_FILE_BYTES: u64 = 16 * 1024;

/// Single-owner Layer-1 persisted display, audio, and ADD HUD hardware preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwPrefs {
    pub night_mode: NightModePolicy,
    pub day_pct: u8,
    pub night_pct: u8,
    /// Explicit Stock `74.00.324A` night trim step (`-5..=+5`), or `None` when driven by `night_pct`.
    pub night_trim_step: Option<i8>,
    pub screen_off_timeout_s: u16,
    pub wake_for_nav: bool,
    pub media_vol: u8,
    pub nav_vol: u8,
    pub call_vol: u8,
    pub music_muted: bool,
    /// Latched once a real OEM backup camera (`CameraSignalState::Locked`) has ever been observed
    /// on this vehicle so `CameraPowerPolicy` keeps the 6 V rear camera rail warm below 15 km/h
    /// even across `IDLE_STREAMOFF` and on forward-pullout drives (stays `false` on cameraless/bench CMUs).
    pub camera_ever_detected: bool,
    pub camera_mode: CameraMode,
    /// Persisted Mazda ADD HUD equipment state observed passively from HEC `0x0124`/`0x0134`:
    /// `None` (unknown/legacy), `Some(true)` (HUD-equipped car -> pre-enable on cold boot),
    /// `Some(false)` (non-HUD car -> stay fail-closed with zero `0x0145` TX).
    pub hud_equipped: Option<bool>,
    /// Persisted Mazda i-ELOOP equipment state observed passively from `0x0123 BF10`, `0x0153`,
    /// `0x0112`, `0x0147`, or `0x0149`: `None` (unknown/legacy), `Some(true)` (i-ELOOP equipped
    /// -> pre-seed `regen_type = 2` + `EEM_VALID_REGEN_EQUIP` on cold boot), `Some(false)`
    /// (explicit `0x0123 BF10 regen_type == 0` non-i-ELOOP car).
    pub ieloop_equipped: Option<bool>,
    /// Persisted ADD HUD active display toggle (`0x0133 [DD 5D]`), `None` if never set by user.
    pub hud_active: Option<bool>,
    /// Persisted ADD HUD auto-brightness toggle (`0x0133 [DD 5F]`), `None` if never set by user.
    pub hud_auto_brightness: Option<bool>,
    /// Persisted ADD HUD brightness offset (`-20..=+20`, `0x0133 [DD 60]`), `None` if never set.
    pub hud_brightness: Option<i8>,
    /// Persisted ADD HUD auto-brightness calibration (`-2..=+2`, `0x0133 [DD 5E]`), `None` if never set.
    pub hud_calibration: Option<i8>,
    /// Persisted ADD HUD vertical height (`-13..=+13`, `0x0133 [DD 5C]`), `None` if never set.
    pub hud_height: Option<i8>,
    pub eq: BTreeMap<AudioEqParam, i8>,
}

impl Default for HwPrefs {
    fn default() -> Self {
        let mut eq = BTreeMap::new();
        for p in [
            AudioEqParam::Bass,
            AudioEqParam::Treble,
            AudioEqParam::Fade,
            AudioEqParam::Balance,
            AudioEqParam::SpeedVolume,
            AudioEqParam::Centerpoint,
            AudioEqParam::Audiopilot,
        ] {
            eq.insert(p, 0);
        }
        Self {
            night_mode: NightModePolicy::Auto,
            day_pct: 50,
            night_pct: 50,
            night_trim_step: Some(0),
            screen_off_timeout_s: 0,
            wake_for_nav: true,
            media_vol: 24,
            nav_vol: 28,
            call_vol: 30,
            music_muted: false,
            camera_ever_detected: false,
            camera_mode: CameraMode::Standard,
            hud_equipped: None,
            ieloop_equipped: None,
            hud_active: None,
            hud_auto_brightness: None,
            hud_brightness: None,
            hud_calibration: None,
            hud_height: None,
            eq,
        }
    }
}

impl HwPrefs {
    /// Extract the 5 persisted `0x0133` ADD HUD preference fields as a [`PersistedHudPrefs`].
    #[inline]
    pub const fn hud_settings_prefs(&self) -> PersistedHudPrefs {
        PersistedHudPrefs {
            active: self.hud_active,
            auto_brightness: self.hud_auto_brightness,
            brightness: self.hud_brightness,
            calibration: self.hud_calibration,
            height: self.hud_height,
        }
    }

    /// Sanitize all loaded values into safe hardware bounds.
    pub fn sanitize(&mut self, max_volume: u8) {
        let max_v = max_volume.clamp(PROMPT_MIN_VOLUME, 100);
        self.day_pct = self.day_pct.min(100);
        self.night_pct = self.night_pct.min(100);
        if let Some(step) = self.night_trim_step {
            self.night_trim_step = Some(step.clamp(BRIGHTNESS_STEP_MIN, BRIGHTNESS_STEP_MAX));
        }
        self.media_vol = self.media_vol.min(max_v);
        self.nav_vol = self.nav_vol.clamp(PROMPT_MIN_VOLUME, max_v);
        self.call_vol = self.call_vol.clamp(PROMPT_MIN_VOLUME, max_v);
        if let Some(v) = self.hud_brightness {
            self.hud_brightness = Some(v.clamp(-20, 20));
        }
        if let Some(v) = self.hud_calibration {
            self.hud_calibration = Some(v.clamp(-2, 2));
        }
        if let Some(v) = self.hud_height {
            self.hud_height = Some(v.clamp(-13, 13));
        }
        for (&param, val) in &mut self.eq {
            *val = param.clamp(*val);
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::with_capacity(512);
        let mode = match self.night_mode {
            NightModePolicy::Auto => "auto",
            NightModePolicy::Day => "day",
            NightModePolicy::Night => "night",
        };
        let _ = writeln!(out, "version=1");
        let camera_mode = match self.camera_mode {
            CameraMode::Standard => "standard",
            CameraMode::Progressive => "progressive",
            CameraMode::Auto => "auto",
        };
        let _ = writeln!(out, "camera_mode={camera_mode}");
        let _ = writeln!(out, "night_mode={mode}");
        let _ = writeln!(out, "day_pct={}", self.day_pct);
        let _ = writeln!(out, "night_pct={}", self.night_pct);
        write_opt_i8(&mut out, "night_trim", self.night_trim_step);
        let _ = writeln!(out, "screen_off_timeout={}", self.screen_off_timeout_s);
        let _ = writeln!(out, "wake_for_nav={}", u8::from(self.wake_for_nav));
        let _ = writeln!(out, "media_vol={}", self.media_vol);
        let _ = writeln!(out, "nav_vol={}", self.nav_vol);
        let _ = writeln!(out, "call_vol={}", self.call_vol);
        let _ = writeln!(out, "music_muted={}", u8::from(self.music_muted));
        let _ = writeln!(
            out,
            "camera_ever_detected={}",
            u8::from(self.camera_ever_detected)
        );
        write_opt_bool(&mut out, "hud_equipped", self.hud_equipped);
        write_opt_bool(&mut out, "ieloop_equipped", self.ieloop_equipped);
        write_opt_bool(&mut out, "hud_active", self.hud_active);
        write_opt_bool(&mut out, "hud_auto_brightness", self.hud_auto_brightness);
        write_opt_i8(&mut out, "hud_brightness", self.hud_brightness);
        write_opt_i8(&mut out, "hud_calibration", self.hud_calibration);
        write_opt_i8(&mut out, "hud_height", self.hud_height);
        for (&param, &val) in &self.eq {
            let name = match param {
                AudioEqParam::Bass => "eq_bass",
                AudioEqParam::Treble => "eq_treble",
                AudioEqParam::Fade => "eq_fade",
                AudioEqParam::Balance => "eq_balance",
                AudioEqParam::SpeedVolume => "eq_speed_volume",
                AudioEqParam::Centerpoint => "eq_centerpoint",
                AudioEqParam::Audiopilot => "eq_audiopilot",
            };
            let _ = writeln!(out, "{name}={val}");
        }
        out
    }

    pub fn decode(text: &str, max_volume: u8) -> Self {
        let mut prefs = Self::default();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            prefs.apply_kv(k.trim(), v.trim());
        }
        prefs.sanitize(max_volume);
        prefs
    }

    fn apply_kv(&mut self, key: &str, val: &str) {
        match key {
            "night_mode" => match val {
                "auto" => self.night_mode = NightModePolicy::Auto,
                "day" => self.night_mode = NightModePolicy::Day,
                "night" => self.night_mode = NightModePolicy::Night,
                _ => {}
            },
            "day_pct" => parse_u8(&mut self.day_pct, val),
            "night_pct" => parse_u8(&mut self.night_pct, val),
            "night_trim" => parse_opt_i8(&mut self.night_trim_step, val),
            "screen_off_timeout" => {
                if let Ok(n) = val.parse::<u16>() {
                    self.screen_off_timeout_s = n;
                }
            }
            "wake_for_nav" => self.wake_for_nav = matches!(val, "1" | "true"),
            "media_vol" => parse_u8(&mut self.media_vol, val),
            "nav_vol" => parse_u8(&mut self.nav_vol, val),
            "call_vol" => parse_u8(&mut self.call_vol, val),
            "music_muted" => self.music_muted = matches!(val, "1" | "true"),
            "camera_mode" => {
                self.camera_mode = match val {
                    "auto" => CameraMode::Auto,
                    "progressive" => CameraMode::Progressive,
                    "standard" => CameraMode::Standard,
                    _ => {
                        eprintln!("mzdd: unknown camera_mode in hw-prefs.cfg, using standard");
                        CameraMode::Standard
                    }
                }
            }
            "camera_ever_detected" => self.camera_ever_detected = matches!(val, "1" | "true"),
            "hud_equipped" => parse_opt_bool(&mut self.hud_equipped, val),
            "ieloop_equipped" => parse_opt_bool(&mut self.ieloop_equipped, val),
            "hud_active" => parse_opt_bool(&mut self.hud_active, val),
            "hud_auto_brightness" => parse_opt_bool(&mut self.hud_auto_brightness, val),
            "hud_brightness" => parse_opt_i8(&mut self.hud_brightness, val),
            "hud_calibration" => parse_opt_i8(&mut self.hud_calibration, val),
            "hud_height" => parse_opt_i8(&mut self.hud_height, val),
            "eq_bass" => parse_eq(&mut self.eq, AudioEqParam::Bass, val),
            "eq_treble" => parse_eq(&mut self.eq, AudioEqParam::Treble, val),
            "eq_fade" => parse_eq(&mut self.eq, AudioEqParam::Fade, val),
            "eq_balance" => parse_eq(&mut self.eq, AudioEqParam::Balance, val),
            "eq_speed_volume" => parse_eq(&mut self.eq, AudioEqParam::SpeedVolume, val),
            "eq_centerpoint" => parse_eq(&mut self.eq, AudioEqParam::Centerpoint, val),
            "eq_audiopilot" => parse_eq(&mut self.eq, AudioEqParam::Audiopilot, val),
            _ => {}
        }
    }

    /// Load & sanitize `hw-prefs.cfg` strictly with `O_NOFOLLOW` + regular-file size cap.
    pub fn load_file(path: &Path, max_volume: u8) -> io::Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let meta = f.metadata()?;
        if !meta.file_type().is_file() || meta.len() > MAX_PREFS_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hw-prefs file is not a bounded regular file",
            ));
        }
        let mut buf = String::new();
        f.take(MAX_PREFS_FILE_BYTES + 1).read_to_string(&mut buf)?;
        if buf.len() as u64 > MAX_PREFS_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hw-prefs exceeded size limit",
            ));
        }
        Ok(Self::decode(&buf, max_volume))
    }

    /// Atomically write `hw-prefs.cfg` (`0600`, `O_CREAT | O_EXCL | O_NOFOLLOW` temp -> `fsync` ->
    /// `rename` -> parent dir `fsync`).
    pub fn save_file_atomic(&self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing symlinked or non-directory prefs parent {}",
                            parent.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
            }
            Err(e) => return Err(e),
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid prefs path"))?;
        let tmp_path: PathBuf = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp_path);

        let payload = self.encode();
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp_path)?;
            f.write_all(payload.as_bytes())?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)?;
        dir.sync_all()?;
        Ok(())
    }
}

struct PrefsWriterState {
    pending: Option<(PathBuf, HwPrefs)>,
    submitted_gen: u64,
    completed_gen: u64,
    successful_gen: u64,
    stop: bool,
}

/// Non-blocking coalescing background writer for `hw-prefs.cfg` (mirrors `AsyncAlsaWorker`).
///
/// Rapid volume-knob detents, SWC presses, and EQ/brightness updates overwrite `pending` in
/// `< 1 us` without ever stalling `mzdd`'s main `epoll` reactor (keeping Reverse failover,
/// 100 Hz LVDS touch, and ALSA latency-free). The worker thread (`mzd-prefs`, spawned lazily on
/// first submit) commits each coalesced snapshot atomically (`f.sync_all() + rename + dir.sync_all()`),
/// and [`Self::flush_blocking`] provides a synchronous durability barrier strictly before ACC-OFF
/// `PowerdownReady`/`PowerHold(false)`, reboots, or shutdown.
pub struct AsyncHwPrefsWriter {
    shared: Arc<(Mutex<PrefsWriterState>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Default for AsyncHwPrefsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncHwPrefsWriter {
    pub fn new() -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(PrefsWriterState {
                    pending: None,
                    submitted_gen: 0,
                    completed_gen: 0,
                    successful_gen: 0,
                    stop: false,
                }),
                Condvar::new(),
            )),
            handle: None,
        }
    }

    fn ensure_worker_started(&mut self) -> bool {
        if self.handle.is_some() {
            return true;
        }
        let shared = Arc::clone(&self.shared);
        match thread::Builder::new()
            .name("mzd-prefs".to_string())
            .spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let (job, gen) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while st.pending.is_none() && !st.stop {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if let Some((path, prefs)) = st.pending.take() {
                            (Some((path, prefs)), st.submitted_gen)
                        } else if st.stop {
                            break;
                        } else {
                            continue;
                        }
                    };
                    if let Some((path, prefs)) = job {
                        let result = prefs.save_file_atomic(&path);
                        if let Err(ref e) = result {
                            eprintln!("mzdd: failed to persist hw-prefs {}: {e}", path.display());
                        }
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if result.is_ok() {
                            st.successful_gen = gen;
                        }
                        if gen > st.completed_gen {
                            st.completed_gen = gen;
                        }
                        cv.notify_all();
                    }
                }
            }) {
            Ok(h) => {
                self.handle = Some(h);
                true
            }
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-prefs worker (falling back to sync): {e}");
                false
            }
        }
    }

    /// Enqueue the latest `HwPrefs` snapshot for immediate coalesced background persistence.
    pub fn submit(&mut self, path: PathBuf, prefs: HwPrefs) {
        if !self.ensure_worker_started() {
            if let Err(e) = prefs.save_file_atomic(&path) {
                eprintln!("mzdd: failed to persist hw-prefs {}: {e}", path.display());
            }
            return;
        }
        self.enqueue(path, prefs);
    }

    /// Keep a potentially slow disk write out of the reactor even if thread creation fails.
    pub(crate) fn submit_tracked(&mut self, path: PathBuf, prefs: HwPrefs) -> Option<u64> {
        self.ensure_worker_started()
            .then(|| self.enqueue(path, prefs))
    }

    /// A later coalesced snapshot also contains the pending camera preference.
    pub(crate) fn completion(&self, generation: u64) -> Option<bool> {
        let st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        (st.completed_gen >= generation).then_some(st.successful_gen >= generation)
    }

    fn enqueue(&self, path: PathBuf, prefs: HwPrefs) -> u64 {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.submitted_gen = st.submitted_gen.saturating_add(1);
        st.pending = Some((path, prefs));
        cv.notify_one();
        st.submitted_gen
    }

    /// Block until every previously submitted `HwPrefs` snapshot has finished its atomic disk write.
    pub fn flush_blocking(&self) {
        if self.handle.is_none() {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let target = st.submitted_gen;
        while st.completed_gen < target || st.pending.is_some() {
            if st.stop && st.pending.is_none() {
                break;
            }
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for AsyncHwPrefsWriter {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let (lock, cv) = &*self.shared;
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.stop = true;
                cv.notify_all();
            }
            let _ = h.join();
        }
    }
}

fn write_opt_bool(out: &mut String, key: &str, val: Option<bool>) {
    match val {
        Some(true) => {
            let _ = writeln!(out, "{key}=1");
        }
        Some(false) => {
            let _ = writeln!(out, "{key}=0");
        }
        None => {
            let _ = writeln!(out, "{key}=none");
        }
    }
}

fn write_opt_i8(out: &mut String, key: &str, val: Option<i8>) {
    if let Some(v) = val {
        let _ = writeln!(out, "{key}={v}");
    } else {
        let _ = writeln!(out, "{key}=none");
    }
}

fn parse_u8(dst: &mut u8, val: &str) {
    if let Ok(n) = val.parse::<u8>() {
        *dst = n;
    }
}

fn parse_opt_bool(dst: &mut Option<bool>, val: &str) {
    match val {
        "1" | "true" => *dst = Some(true),
        "0" | "false" => *dst = Some(false),
        "none" => *dst = None,
        _ => {}
    }
}

fn parse_opt_i8(dst: &mut Option<i8>, val: &str) {
    if val == "none" {
        *dst = None;
    } else if let Ok(n) = val.parse::<i8>() {
        *dst = Some(n);
    }
}

fn parse_eq(eq: &mut BTreeMap<AudioEqParam, i8>, param: AudioEqParam, val: &str) {
    if let Ok(v) = val.parse::<i8>() {
        eq.insert(param, v);
    }
}
