// SPDX-License-Identifier: GPL-3.0-or-later
//! Path A progress phases and monotonic visual redraw / serial-heartbeat coalescing.

use std::time::Instant;

/// High-level Path A progress phase reported to `/dev/fb0` or CLI callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAProgressPhase {
    Preparing,
    Verifying,
    ResizingMazda,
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
            Self::ResizingMazda => "Resizing Mazda resources",
            Self::UpdatingStorage => "Preparing storage",
            Self::RestoringMazda => "Restoring Mazda resources",
            Self::InstallingOs => "Installing",
            Self::UpdatingBootloader => "Updating bootloader",
            Self::Finalizing => "Finishing up",
            Self::Done => "Complete",
        }
    }
}

/// Decision returned by [`ProgressEmitThrottle::classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressEmitKind {
    /// Identical `(phase, pct, eta)` or within visual cadence window -> skip UI & UART.
    Skip,
    /// Visual state unchanged for `>= 5 s` -> log serial liveness only (zero `/dev/fb0` redraw).
    SerialHeartbeatOnly,
    /// Visual state changed (at `>= 500 ms` cadence, or immediate phase/0%/100%/`Done` transition).
    FullUiAndSerial,
}

/// Coalesces high-frequency progress callbacks so `/dev/fb0` redraws and blocking 115200-baud UART
/// logs fire immediately on phase/boundary/`Done` transitions and at most once per `500 ms` on
/// intra-phase `pct`/`eta` changes, with a 5-second serial liveness heartbeat during silent gaps.
/// Also enforces a strict monotonic `max_pct` latch so displayed progress can never jump backward.
#[derive(Debug, Default)]
pub struct ProgressEmitThrottle {
    last_phase: Option<PathAProgressPhase>,
    last_pct: Option<u8>,
    max_pct: u8,
    last_eta: Option<String>,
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
    /// for fast single-slot OS updates).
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
        now: Instant,
    ) -> (ProgressEmitKind, u8) {
        let clamped = pct.min(100).max(self.max_pct);
        self.max_pct = clamped;
        let phase_changed =
            self.last_phase != Some(phase) || matches!(phase, PathAProgressPhase::Done);
        let boundary_pct_changed =
            (clamped == 0 || clamped == 100) && self.last_pct != Some(clamped);
        let visual_changed =
            phase_changed || self.last_pct != Some(clamped) || self.last_eta.as_deref() != eta;

        if visual_changed {
            let immediate = phase_changed || boundary_pct_changed;
            let min_interval = self.effective_visual_interval();
            let ui_ready = self
                .last_ui_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval);
            if immediate || ui_ready {
                self.last_phase = Some(phase);
                self.last_pct = Some(clamped);
                self.last_eta = eta.map(ToString::to_string);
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
        now: Instant,
    ) -> ProgressEmitKind {
        self.classify_monotonic(phase, pct, eta, now).0
    }
}
