// SPDX-License-Identifier: GPL-3.0-or-later
//! Path A progress phases, dynamic throughput-calibrated ETA smoothing, and monotonic visual
//! redraw / serial-heartbeat coalescing.

use std::time::Instant;

/// High-level Path A progress phase reported to `/dev/fb0` or CLI callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAProgressPhase {
    Preparing,
    Verifying,
    BackingUpMazda,
    UpdatingStorage,
    RestoringMazda,
    InstallingOs,
    UpdatingBootloader,
    Finalizing,
    Done,
}

impl PathAProgressPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Verifying => "Verifying",
            Self::BackingUpMazda => "Backing up Mazda resources",
            Self::UpdatingStorage => "Preparing storage",
            Self::RestoringMazda => "Restoring Mazda resources",
            Self::InstallingOs => "Installing",
            Self::UpdatingBootloader => "Updating bootloader",
            Self::Finalizing => "Finishing up",
            Self::Done => "Complete",
        }
    }
}

/// Format a real dynamic ETA string from measured throughput (never hardcodes "2-4 min").
pub fn format_dynamic_eta(done_bytes: u64, total_bytes: u64, elapsed_secs: f64) -> Option<String> {
    if total_bytes == 0 || done_bytes == 0 || elapsed_secs < 1.5 {
        return None;
    }
    if done_bytes >= total_bytes {
        return Some("Finishing up...".to_string());
    }
    let rate = (done_bytes as f64) / elapsed_secs;
    if rate <= 1.0 {
        return None;
    }
    let rem_s = (((total_bytes - done_bytes) as f64) / rate).ceil() as u64;
    if rem_s < 45 {
        Some("Less than 1 min remaining".to_string())
    } else {
        let mins = rem_s.div_ceil(60);
        Some(format!("About {mins} min remaining"))
    }
}

/// Smooths raw dynamic ETA estimates with minute-boundary hysteresis (`+15 s` step-up margin)
/// so `"About 4 min remaining"` <-> `"About 5 min remaining"` never oscillates across minute
/// boundaries when burst USB/eMMC throughput fluctuates slightly.
#[derive(Debug, Default, Clone)]
pub struct EtaSmoother {
    /// Last emitted minute bucket: `None` = not yet shown, `Some(0)` = `< 1 min`,
    /// `Some(n)` (`n >= 1`) = `"About {n} min remaining"`.
    last_bucket: Option<u64>,
}

impl EtaSmoother {
    /// Margin in seconds required above a bucket's upper bound before stepping UP a minute.
    pub const STEP_UP_HYSTERESIS_SECS: u64 = 15;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn format(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes == 0 || done_bytes == 0 || elapsed_secs < 1.5 {
            return None;
        }
        if done_bytes >= total_bytes {
            self.last_bucket = Some(0);
            return Some("Finishing up...".to_string());
        }
        let rate = (done_bytes as f64) / elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        let rem_s = (((total_bytes - done_bytes) as f64) / rate).ceil() as u64;
        Some(self.format_remaining_secs(rem_s))
    }

    pub fn format_remaining_secs(&mut self, rem_s: u64) -> String {
        let raw_bucket = if rem_s < 45 { 0 } else { rem_s.div_ceil(60) };
        let bucket = match self.last_bucket {
            None => raw_bucket,
            Some(prev) if raw_bucket == prev => prev,
            Some(prev) if raw_bucket > prev => {
                let upper_bound = if prev == 0 {
                    44
                } else {
                    prev.saturating_mul(60)
                };
                if rem_s > upper_bound.saturating_add(Self::STEP_UP_HYSTERESIS_SECS) {
                    raw_bucket
                } else {
                    prev
                }
            }
            Some(_) => raw_bucket,
        };
        self.last_bucket = Some(bucket);
        if bucket == 0 {
            "Less than 1 min remaining".to_string()
        } else {
            format!("About {bucket} min remaining")
        }
    }
}

/// Single overall weighted ETA tracker spanning an entire Path A Install or Restore Factory run
/// (never resets between Backup and Restore phases!). Calibrates dynamically from live `p1` byte
/// counts and measured read/write throughput, smoothing minute boundaries via [`EtaSmoother`].
#[derive(Debug, Clone)]
pub struct OverallEtaTracker {
    is_install: bool,
    p1_total_bytes: u64,
    backup_rate_bps: Option<f64>,
    restore_rate_bps: Option<f64>,
    smoother: EtaSmoother,
}

impl OverallEtaTracker {
    /// Conservative initial RelFS read throughput before live backup bytes flow (`~11 MB/s`).
    const DEFAULT_BACKUP_BPS: f64 = 11.0 * 1024.0 * 1024.0;
    /// Empirical RelFS `-B:4096` `trans=5020` write-to-read ratio (~0.45x of read rate).
    const RESTORE_TO_BACKUP_RATIO: f64 = 0.45;
    /// Empirical USB tar SHA-256 readback verify throughput (`~28 MB/s`).
    const VERIFY_READ_BPS: f64 = 28.0 * 1024.0 * 1024.0;
    const FSCK_SECS: f64 = 18.0;
    const MBR_MKFS_SECS: f64 = 8.0;
    const SLOT_INSTALL_SECS: f64 = 28.0;
    const FLASH_BOOTLOADER_SECS: f64 = 36.0;
    const UNINSTALL_FLASH_SECS: f64 = 28.0;

    pub fn new(is_install: bool, p1_total_bytes: u64) -> Self {
        Self {
            is_install,
            p1_total_bytes,
            backup_rate_bps: None,
            restore_rate_bps: None,
            smoother: EtaSmoother::new(),
        }
    }

    pub fn set_p1_total_bytes(&mut self, bytes: u64) {
        if bytes > 0 {
            self.p1_total_bytes = bytes;
        }
    }

    fn effective_backup_bps(&self) -> f64 {
        self.backup_rate_bps
            .filter(|r| r.is_finite() && *r > 64.0 * 1024.0)
            .unwrap_or(Self::DEFAULT_BACKUP_BPS)
    }

    fn effective_restore_bps(&self) -> f64 {
        if let Some(r) = self
            .restore_rate_bps
            .filter(|r| r.is_finite() && *r > 64.0 * 1024.0)
        {
            return r;
        }
        (self.effective_backup_bps() * Self::RESTORE_TO_BACKUP_RATIO).max(2.0 * 1024.0 * 1024.0)
    }

    fn tail_after_restore_secs(&self) -> f64 {
        if self.is_install {
            Self::FSCK_SECS + Self::SLOT_INSTALL_SECS + Self::FLASH_BOOTLOADER_SECS
        } else {
            Self::FSCK_SECS + 8.0
        }
    }

    fn tail_after_backup_secs(&self) -> f64 {
        let p1_f = self.p1_total_bytes as f64;
        let verify_s = p1_f / Self::VERIFY_READ_BPS;
        let restore_s = p1_f / self.effective_restore_bps();
        let mid_s = if self.is_install {
            Self::MBR_MKFS_SECS
        } else {
            Self::UNINSTALL_FLASH_SECS + Self::MBR_MKFS_SECS
        };
        verify_s + mid_s + restore_s + self.tail_after_restore_secs()
    }

    /// Update live backup progress (`done / total` bytes in `phase_elapsed_secs`) and format ONE
    /// overall remaining-time string across the entire Install or Restore Factory operation.
    pub fn on_backup_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes > 0 {
            self.p1_total_bytes = total_bytes;
        }
        if done_bytes == 0 || total_bytes == 0 || phase_elapsed_secs < 1.5 {
            return None;
        }
        let rate = (done_bytes as f64) / phase_elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        self.backup_rate_bps = Some(rate);
        let rem_backup_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let total_rem = (rem_backup_s + self.tail_after_backup_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }

    /// Update live backup-tar SHA-256 verification progress (`done / total` bytes).
    pub fn on_verify_backup_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        let rate = if done_bytes > 0 && phase_elapsed_secs >= 0.5 {
            ((done_bytes as f64) / phase_elapsed_secs).max(Self::VERIFY_READ_BPS * 0.25)
        } else {
            Self::VERIFY_READ_BPS
        };
        let rem_verify_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let p1_f = self.p1_total_bytes.max(total_bytes) as f64;
        let restore_s = p1_f / self.effective_restore_bps();
        let mid_s = if self.is_install {
            Self::MBR_MKFS_SECS
        } else {
            Self::UNINSTALL_FLASH_SECS + Self::MBR_MKFS_SECS
        };
        let total_rem =
            (rem_verify_s + mid_s + restore_s + self.tail_after_restore_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }

    /// Format remaining overall time for a milestone step (`rem_secs_from_here`).
    pub fn on_milestone_remaining_secs(&mut self, rem_secs: u64) -> String {
        self.smoother.format_remaining_secs(rem_secs)
    }

    /// Estimated remaining overall seconds right before `RestoringMazda` starts.
    pub fn pre_restore_remaining_secs(&self) -> u64 {
        let p1_f = self.p1_total_bytes as f64;
        let restore_s = p1_f / self.effective_restore_bps();
        (restore_s + self.tail_after_restore_secs()).ceil() as u64
    }

    /// Update live restore progress (`done / total` bytes in `phase_elapsed_secs`) and format ONE
    /// continuous overall remaining-time string.
    pub fn on_restore_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes > 0 && self.p1_total_bytes == 0 {
            self.p1_total_bytes = total_bytes;
        }
        if done_bytes == 0 || total_bytes == 0 || phase_elapsed_secs < 1.5 {
            return Some(
                self.smoother
                    .format_remaining_secs(self.pre_restore_remaining_secs()),
            );
        }
        let rate = (done_bytes as f64) / phase_elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        self.restore_rate_bps = Some(rate);
        let rem_restore_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let total_rem = (rem_restore_s + self.tail_after_restore_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }
}

/// Decision returned by [`ProgressEmitThrottle::classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressEmitKind {
    /// Identical `(phase, pct, eta, multi_minute)` or within visual cadence window -> skip UI & UART.
    Skip,
    /// Visual state unchanged for `>= 5 s` -> log serial liveness only (zero `/dev/fb0` redraw).
    SerialHeartbeatOnly,
    /// Visual state changed (at `>= 500 ms` cadence, or immediate phase/0%/100%/`Done` transition).
    FullUiAndSerial,
}

/// Coalesces high-frequency 64 KiB chunk callbacks (e.g. ~61,000 callbacks across an 878 MiB
/// `p1` backup/verify/restore cycle) so `/dev/fb0` redraws and blocking 115200-baud UART logs
/// fire immediately on phase/boundary/`Done` transitions and at most once per `500 ms` on
/// intra-phase `pct`/`eta` changes, with a 5-second serial liveness heartbeat during silent gaps.
/// Also enforces a strict monotonic `max_pct` latch so displayed progress can never jump backward.
#[derive(Debug, Default)]
pub struct ProgressEmitThrottle {
    last_phase: Option<PathAProgressPhase>,
    last_pct: Option<u8>,
    max_pct: u8,
    last_eta: Option<String>,
    last_multi_minute: Option<bool>,
    last_ui_emit: Option<Instant>,
    last_serial_emit: Option<Instant>,
    visual_interval: Option<std::time::Duration>,
}

impl ProgressEmitThrottle {
    /// Minimum visual redraw interval for intra-phase `pct`/`eta` updates (`500 ms` = max 2 Hz).
    pub const MIN_VISUAL_REDRAW_INTERVAL: std::time::Duration =
        std::time::Duration::from_millis(500);
    pub const SERIAL_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

    pub fn new() -> Self {
        Self::default()
    }

    /// Create a throttle with a custom minimum intra-phase visual redraw interval (e.g. `250 ms`
    /// for fast single-slot OS updates while keeping `500 ms` default for multi-minute `p1` ops).
    pub fn with_visual_interval(interval: std::time::Duration) -> Self {
        Self {
            visual_interval: Some(interval),
            ..Self::default()
        }
    }

    fn effective_visual_interval(&self) -> std::time::Duration {
        self.visual_interval
            .unwrap_or(Self::MIN_VISUAL_REDRAW_INTERVAL)
    }

    /// Classify emission cadence while clamping `pct` monotonically (`>= max_pct` seen so far).
    /// Returns `(kind, monotonic_pct)`.
    pub fn classify_monotonic(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute: bool,
        now: Instant,
    ) -> (ProgressEmitKind, u8) {
        let clamped = pct.min(100).max(self.max_pct);
        self.max_pct = clamped;
        let phase_or_mode_changed = self.last_phase != Some(phase)
            || self.last_multi_minute != Some(multi_minute)
            || matches!(phase, PathAProgressPhase::Done);
        let boundary_pct_changed =
            (clamped == 0 || clamped == 100) && self.last_pct != Some(clamped);
        let visual_changed = phase_or_mode_changed
            || self.last_pct != Some(clamped)
            || self.last_eta.as_deref() != eta;

        if visual_changed {
            let immediate = phase_or_mode_changed || boundary_pct_changed;
            let min_interval = self.effective_visual_interval();
            let ui_ready = self
                .last_ui_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval);
            if immediate || ui_ready {
                self.last_phase = Some(phase);
                self.last_pct = Some(clamped);
                self.last_eta = eta.map(ToString::to_string);
                self.last_multi_minute = Some(multi_minute);
                self.last_ui_emit = Some(now);
                self.last_serial_emit = Some(now);
                return (ProgressEmitKind::FullUiAndSerial, clamped);
            }
            return (ProgressEmitKind::Skip, clamped);
        }
        if self.last_serial_emit.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= Self::SERIAL_HEARTBEAT_INTERVAL
        }) {
            self.last_serial_emit = Some(now);
            return (ProgressEmitKind::SerialHeartbeatOnly, clamped);
        }
        (ProgressEmitKind::Skip, clamped)
    }

    pub fn classify(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute: bool,
        now: Instant,
    ) -> ProgressEmitKind {
        self.classify_monotonic(phase, pct, eta, multi_minute, now)
            .0
    }
}
