// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed phase enum and supporting types for [`super::TauRouteGate`].

use super::{AUDIO_SRC_AM, AUDIO_SRC_AUX, AUDIO_SRC_CD, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM};
use super::{
    TAU_POST_BOSE_WAKE_SETTLE_MS, TAU_PREWAKE_BOSE_FALLBACK_MS, TAU_PREWAKE_NONBOSE_SETTLE_MS,
    TAU_ROUTE_RETRY_OFFSETS_MS,
};
use crate::bus::HwBusCommand;
use mzd_protocol::RadioBand;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedLastMode {
    pub ent_muted: bool,
    pub active_src: u8,
    pub prev_src: u8,
    pub broadcast_src: u8,
    pub current_src: u8,
}

/// Entertainment source the amplifier plays underneath calls, voice and prompts
/// (`CmdSetMediaSource`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TauMediaInput {
    /// The head unit's own line, carrying Guest media.
    #[default]
    CmuMedia,
    /// The FM/AM tuner. `0x01A1` does not name a band, so `freq_khz` is tuned right after its band
    /// is selected; `None` leaves the tuner on its last station.
    Tuner {
        band: RadioBand,
        freq_khz: Option<u32>,
        /// HD Radio channel of that station, `1` = HD1.
        hd_channel: u8,
    },
    /// The built-in CD drive.
    Disc,
    /// The AUX jack.
    Aux,
}

impl TauMediaInput {
    /// Source index in `0x01B4` / `0x019D`.
    pub const fn source_index(self) -> u8 {
        match self {
            Self::CmuMedia => AUDIO_SRC_CMUMEDIA,
            Self::Tuner {
                band: RadioBand::Fm,
                ..
            } => AUDIO_SRC_FM,
            Self::Tuner {
                band: RadioBand::Am,
                ..
            } => AUDIO_SRC_AM,
            Self::Disc => AUDIO_SRC_CD,
            Self::Aux => AUDIO_SRC_AUX,
        }
    }

    pub const fn is_tuner(self) -> bool {
        matches!(self, Self::Tuner { .. })
    }

    /// The Guest's own media; the other sources reach the amplifier without the head unit.
    pub const fn is_guest(self) -> bool {
        matches!(self, Self::CmuMedia)
    }

    /// Name in flight recorder lines.
    pub const fn label(self) -> &'static str {
        match self.source_index() {
            AUDIO_SRC_FM => "fm",
            AUDIO_SRC_AM => "am",
            AUDIO_SRC_CD => "disc",
            AUDIO_SRC_AUX => "aux",
            _ => "cmumedia",
        }
    }
}

/// Decision returned when feeding a hardware `0x019c` (`AmpTrim { bose_amp }`) event into
/// [`super::TauRouteGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmpTrimDecision {
    /// Apply `set_bose_amp(bose_amp)` and publish `HalEvent::Audio` normally.
    Apply,
    /// Defer a transient post-ACC `bose=false` boot blip while the Bose external amp is still
    /// powering up on MS-CAN (`T_acc + ~225 ms` on real cars). `first_deferred` is `true` only on
    /// the first suppressed blip in the current ACC wake window for deduplicated flight logging.
    DeferredPrewakeBoot { first_deferred: bool },
}

/// Reason why [`super::TauRouteGate::poll_route_detailed`] emitted routing commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TauRouteReason {
    /// Normal `acc=true` cold boot (`MSG_VBS_READY + LastMode` or `600 ms` fallback).
    ColdBoot,
    /// Guest request to switch between CMU media and the tuner.
    MediaChange,
    /// Post-PreWake / Post-Quiesce ACC-ON wake window satisfied (`AmpTrim { bose_amp: true }` +
    /// `100 ms` settle, `0x0195` `Connected` + `100 ms` settle, `1,200 ms` Bose fallback, or
    /// `900 ms` non-Bose settle).
    PrewakeAccWake { bose_confirmed: bool },
    /// One-shot self-healing re-route after a late post-route `AmpTrim { bose_amp: true }`.
    LateBoseReroute,
    /// Bounded closed-loop retry (`attempt = 2..=5`) after neither `0x019D` (`active_src == 0x10`)
    /// nor a post-route non-zero `0x019B` volume ACK confirmed TAU accepted `CMUMEDIA`.
    ClosedLoopRetry { attempt: u8 },
    /// `CmdSetMediaSource` or a tuner band change replaced the source while already routed.
    SourceChange,
}

/// Emission bundle returned by [`super::TauRouteGate::poll_route_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TauRouteEmission {
    pub cmds: Vec<HwBusCommand>,
    pub reason: TauRouteReason,
    /// 1-based attempt number (`1` = initial / late-Bose route, `2..=5` = closed-loop retry).
    pub attempt: u8,
    /// `true` on the first spaced step (`t + 0 ms`) of an attempt.
    pub seq_started: bool,
    /// `true` on the final spaced step of an attempt (marks routed & triggers stream sync).
    pub seq_completed: bool,
    /// Resolved `off_src` for flight-recorder logging.
    pub off_src: u8,
    /// Whether `SoftMute OFF` (`0x0187 [0xA0, 0x24, 0x01, 0x01]`) is scheduled in this sequence.
    pub soft_unmute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScheduledTauTx {
    pub(crate) due_ms: u64,
    pub(crate) cmd: HwBusCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveRouteMeta {
    pub(crate) reason: TauRouteReason,
    pub(crate) attempt: u8,
    pub(crate) off_src: u8,
    pub(crate) soft_unmute: bool,
}

/// Post-ACC `0x0195` (`TAU_Status`) readiness state tracked inside [`AccWakeWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TauWakeReadiness {
    /// No qualifying post-ACC `0x0195` transition observed yet.
    #[default]
    Unknown,
    /// Explicit post-ACC `Standby`/`Disconnected` observed; awaiting `Connected`.
    NotReady { status_rechecked: bool },
    /// Qualifying post-ACC `Connected` observed at `at_ms`.
    Ready {
        at_ms: u64,
        saw_not_ready: bool,
        status_rechecked: bool,
    },
}

impl TauWakeReadiness {
    #[inline]
    pub(crate) const fn saw_not_ready(self) -> bool {
        match self {
            Self::Unknown => false,
            Self::NotReady { .. } => true,
            Self::Ready { saw_not_ready, .. } => saw_not_ready,
        }
    }

    #[inline]
    pub(crate) const fn ready_at_ms(self) -> Option<u64> {
        match self {
            Self::Ready { at_ms, .. } => Some(at_ms),
            Self::Unknown | Self::NotReady { .. } => None,
        }
    }

    #[inline]
    pub(crate) const fn status_rechecked(self) -> bool {
        match self {
            Self::Unknown => false,
            Self::NotReady { status_rechecked }
            | Self::Ready {
                status_rechecked, ..
            } => status_rechecked,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AccWakeWindow {
    pub(crate) started_ms: u64,
    pub(crate) bose_expected: bool,
    pub(crate) saw_bose_boot_transient: bool,
    pub(crate) pending_bose_false_drop: bool,
    pub(crate) bose_ready_at_ms: Option<u64>,
    pub(crate) tau: TauWakeReadiness,
}

impl AccWakeWindow {
    pub(crate) const fn fallback_ms(self) -> u64 {
        self.started_ms.saturating_add(if self.bose_expected {
            TAU_PREWAKE_BOSE_FALLBACK_MS
        } else {
            TAU_PREWAKE_NONBOSE_SETTLE_MS
        })
    }

    pub(crate) fn route_ready_at_ms(self) -> u64 {
        let fallback = self.fallback_ms();
        let settle = |t: u64| t.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS);
        let tau_ready_at = self.tau.ready_at_ms();
        let ready = if self.bose_expected {
            self.bose_ready_at_ms
                .map(|bose| settle(bose.max(tau_ready_at.unwrap_or(0))))
                .unwrap_or(fallback)
        } else {
            tau_ready_at.map(settle).unwrap_or(fallback).min(fallback)
        };
        if self.tau.saw_not_ready() {
            // Explicit Standby / Disconnected is stronger evidence than a missing report.
            // Reserve the first retry slot (+600 ms) for a read-only status probe, with a hard
            // fallback cap at the second retry slot (+1,400 ms) even if no reply arrives.
            let deadline = fallback.saturating_add(TAU_ROUTE_RETRY_OFFSETS_MS[1]);
            return tau_ready_at
                .map(settle)
                .unwrap_or(deadline)
                .max(ready)
                .min(deadline);
        }
        ready
    }

    pub(crate) fn probe_at_ms(self) -> Option<u64> {
        matches!(
            self.tau,
            TauWakeReadiness::NotReady {
                status_rechecked: false
            }
        )
        .then(|| {
            self.fallback_ms()
                .saturating_add(TAU_ROUTE_RETRY_OFFSETS_MS[0])
        })
    }
}

/// Active transmission metadata carried inside [`TauRoutePhase::TransmittingSequence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransmittingRouteState {
    pub(crate) meta: ActiveRouteMeta,
    pub(crate) pending_tx: VecDeque<ScheduledTauTx>,
    pub(crate) source_select_sent: bool,
    pub(crate) confirmed: bool,
    pub(crate) first_attempt_started_ms: u64,
    pub(crate) next_retry_idx: usize,
    pub(crate) prior_routed_at_ms: Option<u64>,
    pub(crate) late_bose_reroute_at_ms: Option<u64>,
}

/// Explicit routing phase of [`super::TauRouteGate`].
///
/// Replaces the 10 overlapping booleans/timers (`routed`, `routed_at_ms`, `reroute_at_ms`,
/// `route_confirmed`, `source_select_sent`, `first_attempt_started_ms`, `active_meta`,
/// `pending_tx`, `next_retry_idx`, `next_retry_at_ms`) with exhaustive state transitions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TauRoutePhase {
    /// Waiting for cold-boot (`0x0242` / `600 ms`) or post-ACC wake readiness.
    #[default]
    AwaitingReady,
    /// Actively draining a 60 ms-spaced `EventMute ON -> SourceSelect -> EventMute OFF` sequence.
    TransmittingSequence(TransmittingRouteState),
    /// At least one `CMUMEDIA` sequence completed; awaiting `0x019D`/`0x019B` confirmation with
    /// optional bounded closed-loop retry or one-shot late-Bose reroute.
    RoutedAwaitingAck {
        routed_at_ms: u64,
        first_attempt_started_ms: u64,
        next_retry_idx: usize,
        next_retry_at_ms: Option<u64>,
        late_bose_reroute_at_ms: Option<u64>,
    },
    /// TAU confirmed `CMUMEDIA` via `0x019D` (`active_src == 0x10`) or post-route non-zero `0x019B`.
    Confirmed {
        routed_at_ms: u64,
        late_bose_reroute_at_ms: Option<u64>,
    },
}

impl TauRoutePhase {
    #[inline]
    pub const fn is_routed(&self) -> bool {
        match self {
            Self::AwaitingReady => false,
            Self::TransmittingSequence(st) => st.prior_routed_at_ms.is_some(),
            Self::RoutedAwaitingAck { .. } | Self::Confirmed { .. } => true,
        }
    }

    #[inline]
    pub const fn is_confirmed(&self) -> bool {
        match self {
            Self::AwaitingReady | Self::RoutedAwaitingAck { .. } => false,
            Self::TransmittingSequence(st) => st.confirmed,
            Self::Confirmed { .. } => true,
        }
    }

    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        match self {
            Self::TransmittingSequence(st) => !st.pending_tx.is_empty(),
            Self::AwaitingReady | Self::RoutedAwaitingAck { .. } | Self::Confirmed { .. } => false,
        }
    }

    #[inline]
    pub const fn routed_at_ms(&self) -> Option<u64> {
        match self {
            Self::AwaitingReady => None,
            Self::TransmittingSequence(st) => st.prior_routed_at_ms,
            Self::RoutedAwaitingAck { routed_at_ms, .. } | Self::Confirmed { routed_at_ms, .. } => {
                Some(*routed_at_ms)
            }
        }
    }

    #[inline]
    pub(crate) fn schedule_late_bose_reroute(&mut self, at_ms: u64) -> bool {
        match self {
            Self::TransmittingSequence(st) => {
                st.late_bose_reroute_at_ms = Some(at_ms);
                true
            }
            Self::RoutedAwaitingAck {
                late_bose_reroute_at_ms,
                ..
            }
            | Self::Confirmed {
                late_bose_reroute_at_ms,
                ..
            } => {
                *late_bose_reroute_at_ms = Some(at_ms);
                true
            }
            Self::AwaitingReady => false,
        }
    }

    /// Mark route confirmed if `SourceSelect` was sent and confirmation wasn't already recorded.
    pub(crate) fn mark_confirmed(&mut self) -> bool {
        match self {
            Self::AwaitingReady | Self::Confirmed { .. } => false,
            Self::TransmittingSequence(st) => {
                if st.source_select_sent && !st.confirmed {
                    st.confirmed = true;
                    true
                } else {
                    false
                }
            }
            Self::RoutedAwaitingAck {
                routed_at_ms,
                late_bose_reroute_at_ms,
                ..
            } => {
                *self = Self::Confirmed {
                    routed_at_ms: *routed_at_ms,
                    late_bose_reroute_at_ms: *late_bose_reroute_at_ms,
                };
                true
            }
        }
    }
}
