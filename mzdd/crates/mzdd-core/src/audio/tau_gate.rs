// SPDX-License-Identifier: GPL-3.0-or-later
//! Observe-only boot & post-ACC closed-loop wake gate state & observation intake.

use super::tau_types::{
    AccWakeWindow, AmpTrimDecision, CachedLastMode, TauRoutePhase, TauWakeReadiness,
};
use super::TauMediaInput;
use super::{
    AUDIO_SRC_NONE, TAU_BOSE_TRANSIENT_SUPPRESS_MS, TAU_POST_BOSE_WAKE_SETTLE_MS,
    TAU_PREWAKE_BOSE_MIN_ELAPSED_MS, TAU_PREWAKE_MIN_CONNECT_ELAPSED_MS,
};
use crate::bus::{
    AmpStatus2Snapshot, HwBusCommand, SoundSelectStatusSnapshot, TauStatusSnapshot,
    TAU_CONNECT_CONNECTED, TAU_CONNECT_DISCONNECTED, TAU_CONNECT_STANDBY,
};
use mzd_protocol::RadioBand;

/// Observe-only boot & post-ACC closed-loop wake gate for external amp `CMUMEDIA` routing.
///
/// Emits `EventMute ON (0x0187)` -> `60 ms` -> `SourceSelect CMUMEDIA (0x01B4)` -> `60 ms` ->
/// `EventMute OFF (0x0187)` [-> `60 ms` -> `SoftMute OFF (0x0187)`] via a non-blocking
/// tick-scheduled TX queue, tracks closed-loop confirmation via `0x019D` or post-route non-zero
/// `0x019B`, and never emits bus commands while `audio_allowed == false`.
#[derive(Debug, Default, Clone)]
pub struct TauRouteGate {
    pub(super) tau_session_ready: bool,
    pub(super) media_route: super::media::MediaRoute,
    pub(super) phase: TauRoutePhase,
    pub(super) wait_started_ms: Option<u64>,
    pub(super) cached_last_mode: Option<CachedLastMode>,
    pub(super) acc_wake: Option<AccWakeWindow>,
    pub(super) late_bose_reroute_used: bool,
    pub(super) last_tau_status: Option<TauStatusSnapshot>,
    pub(super) last_sound_select: Option<SoundSelectStatusSnapshot>,
    pub(super) last_route_tx_ms: Option<u64>,
    /// Source that every route, re-route and retry selects.
    pub(super) media: TauMediaInput,
    /// `media` was replaced and still has to be sent to the amplifier.
    pub(super) change_due: bool,
    /// Source playing before the latest change; `None` for the boot and wake routes.
    pub(super) changed_from: Option<u8>,
    /// A call or voice session owns the amplifier input, so source changes wait.
    pub(super) input_held: bool,
}

impl TauRouteGate {
    pub fn on_vbs_ready(&mut self, now_ms: u64) {
        self.wait_started_ms.get_or_insert(now_ms);
    }

    pub fn on_last_mode(&mut self, lm: CachedLastMode) {
        self.cached_last_mode = Some(lm);
    }

    #[inline]
    pub const fn phase(&self) -> &TauRoutePhase {
        &self.phase
    }

    #[inline]
    pub const fn is_routed(&self) -> bool {
        self.phase.is_routed()
    }

    #[inline]
    pub const fn is_route_confirmed(&self) -> bool {
        self.phase.is_confirmed()
    }

    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        self.phase.has_pending_tx()
    }

    #[inline]
    pub const fn routed_at_ms(&self) -> Option<u64> {
        self.phase.routed_at_ms()
    }

    pub fn last_tau_status(&self) -> Option<TauStatusSnapshot> {
        self.last_tau_status
    }

    pub fn last_sound_select(&self) -> Option<SoundSelectStatusSnapshot> {
        self.last_sound_select
    }

    pub const fn is_tau_connected(&self) -> bool {
        match self.last_tau_status {
            Some(s) => s.is_connected(),
            None => false,
        }
    }

    /// `true` once a physical TAU has proven online during the current awake session.
    /// Rides through transient `< 3 s` starter-crank `AccOffDebounce` dips while
    /// `DisplayPowerMode` stays `Awake`, and clears immediately when display power sleeps
    /// or when `0x0195` explicitly reports `TAU_CONNECT_DISCONNECTED` (`2`).
    #[inline]
    pub const fn is_session_ready(&self) -> bool {
        self.tau_session_ready
    }

    /// Clear external TAU readiness when display power leaves `Awake` (`StealthDark` /
    /// `PowerHold` / `Quiescing` / `PoweringDown`).
    #[inline]
    pub fn clear_session_ready(&mut self) {
        self.tau_session_ready = false;
    }

    /// Seed or override session TAU readiness strictly for virtual-CMU (`mzd-vm`) simulation.
    #[inline]
    pub fn set_session_ready_for_sim(&mut self, ready: bool) {
        self.tau_session_ready = ready;
    }

    pub fn cached_last_mode(&self) -> Option<CachedLastMode> {
        self.cached_last_mode
    }

    pub fn has_last_mode(&self) -> bool {
        self.cached_last_mode.is_some()
    }

    pub fn has_pending_bose_transient(&self) -> bool {
        self.acc_wake.is_some_and(|w| w.pending_bose_false_drop)
    }

    pub(super) fn route_source(&self) -> u8 {
        self.media_route
            .explicit_input()
            .map_or_else(|| self.media.source_index(), super::MediaInput::source)
    }

    pub const fn media_input(&self) -> TauMediaInput {
        self.media
    }

    /// Choose the entertainment source. While routed, the change runs as its own sequence after
    /// whatever is in flight; before that, the coming route simply selects it.
    pub fn set_media_input(&mut self, input: TauMediaInput) {
        if input == self.media {
            return;
        }
        if !self.change_due {
            self.change_due = true;
            self.changed_from = Some(self.media.source_index());
        }
        self.media = input;
    }

    /// A call or voice session takes the input or gives it back. Handing back selects the tuner but
    /// does not tune it, so a route to it that was still unconfirmed runs again.
    pub fn set_input_held(&mut self, held: bool) {
        if self.input_held
            && !held
            && self.media.is_tuner()
            && matches!(
                self.phase,
                TauRoutePhase::RoutedAwaitingAck {
                    next_retry_at_ms: Some(_),
                    ..
                }
            )
        {
            self.change_due = true;
        }
        self.input_held = held;
    }

    /// Tune the chosen tuner. Returns the command when it is playing `band` right now (Stock does
    /// not mute for this either); otherwise the station goes out with the next source select.
    #[must_use = "forward outbound radio tune command to VIP bus"]
    pub fn tune(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
        hd_channel: u8,
        audio_allowed: bool,
    ) -> Option<HwBusCommand> {
        if !self.media.is_tuner() {
            return None;
        }
        let cmd = HwBusCommand::RadioDirectTune {
            band,
            freq_khz,
            hd_channel,
        };
        let input = TauMediaInput::Tuner {
            band,
            freq_khz: Some(freq_khz),
            hd_channel,
        };
        if audio_allowed && self.is_tuner_playing(band) {
            self.media = input;
            return Some(cmd);
        }
        // The running sequence has not tuned this band yet: let it tune the new station instead.
        let queued = if let TauRoutePhase::TransmittingSequence(st) = &mut self.phase {
            st.pending_tx.iter_mut().find(
                |tx| matches!(tx.cmd, HwBusCommand::RadioDirectTune { band: b, .. } if b == band),
            )
        } else {
            None
        };
        match queued {
            Some(tx) if !self.change_due => {
                tx.cmd = cmd;
                self.media = input;
            }
            _ => self.set_media_input(input),
        }
        None
    }

    /// Seek with the chosen tuner while it is playing. It stops by itself, so later selects leave
    /// its station alone. Otherwise tune one channel further (`next_khz`).
    #[must_use = "forward outbound radio seek command to VIP bus"]
    pub fn seek(&mut self, up: bool, next_khz: u32, audio_allowed: bool) -> Option<HwBusCommand> {
        let TauMediaInput::Tuner { band, .. } = self.media else {
            return None;
        };
        if !(audio_allowed && self.is_tuner_playing(band)) {
            return self.tune(band, next_khz, 1, audio_allowed);
        }
        self.leave_station_to_tuner();
        Some(HwBusCommand::RadioSeek { up })
    }

    /// The tuner that is playing goes to other stations by itself now.
    fn leave_station_to_tuner(&mut self) {
        if let TauMediaInput::Tuner { band, .. } = self.media {
            self.media = TauMediaInput::Tuner {
                band,
                freq_khz: None,
                hd_channel: 1,
            };
        }
    }

    /// A sequence to or from another source than the Guest is under way. If something else took the
    /// input over in between, the rest of it would take the input back;
    /// [`AudioController::sync_tau_router_after_route`] follows as soon as it is done.
    pub(super) fn is_switching_source(&self) -> bool {
        self.has_pending_tx() && (!self.media.is_guest() || self.changed_from.is_some())
    }

    /// The amplifier input is on `band` and nothing under way or waiting will change that.
    fn is_tuner_playing(&self, band: RadioBand) -> bool {
        self.playing_tuner() == Some(band)
    }

    /// Band of the tuner if it is what one hears.
    pub fn playing_tuner(&self) -> Option<RadioBand> {
        self.selected_tuner().filter(|_| !self.input_held)
    }

    /// Band of the tuner once it is the entertainment source and has its station. A call or a voice
    /// session on top does not change that.
    pub fn selected_tuner(&self) -> Option<RadioBand> {
        let TauMediaInput::Tuner { band, .. } = self.media else {
            return None;
        };
        let selected = match &self.phase {
            TauRoutePhase::TransmittingSequence(st) => {
                st.source_select_sent
                    && !st.pending_tx.iter().any(|tx| {
                        matches!(
                            tx.cmd,
                            HwBusCommand::TauSourceSelect { .. }
                                | HwBusCommand::RadioDirectTune { .. }
                        )
                    })
            }
            _ => self.is_routed(),
        };
        (selected && !self.change_due).then_some(band)
    }

    /// Retries wait while a newer source is due. Those of a source change also wait for the end of
    /// a call or voice session instead of cutting into it.
    pub(super) const fn retries_held(&self) -> bool {
        self.change_due || (self.input_held && self.changed_from.is_some())
    }

    #[inline]
    fn is_explicitly_disconnected(&self) -> bool {
        self.last_tau_status
            .is_some_and(|s| s.connect_standby == Some(TAU_CONNECT_DISCONNECTED))
    }

    /// Ingest a decoded `0x0195` (`TAU_Status`, CAN0 `0x411`) snapshot.
    /// Merges populated PID-mask delta fields into `last_tau_status` so partial frames with
    /// `connect_standby: None` never wipe prior `Standby`/`Disconnected`/`Connected` state.
    /// Returns `true` iff any tracked status field changed (for deduplicated flight logging).
    pub fn on_tau_status(
        &mut self,
        snap: TauStatusSnapshot,
        now_ms: u64,
        audio_allowed: bool,
    ) -> bool {
        let merged = match self.last_tau_status {
            Some(prev) => TauStatusSnapshot {
                connect_standby: snap.connect_standby.or(prev.connect_standby),
                tau_type: snap.tau_type.or(prev.tau_type),
                dest_code: snap.dest_code.or(prev.dest_code),
                xm_config: snap.xm_config.or(prev.xm_config),
                rses_connect: snap.rses_connect.or(prev.rses_connect),
                aux_connect: snap.aux_connect.or(prev.aux_connect),
                dab_config: snap.dab_config.or(prev.dab_config),
                raw_payload: snap.raw_payload,
                raw_len: snap.raw_len,
            },
            None => snap,
        };
        let changed = self.last_tau_status.map_or(true, |prev| {
            prev.connect_standby != merged.connect_standby
                || prev.tau_type != merged.tau_type
                || prev.dest_code != merged.dest_code
                || prev.xm_config != merged.xm_config
                || prev.rses_connect != merged.rses_connect
                || prev.aux_connect != merged.aux_connect
                || prev.dab_config != merged.dab_config
        });
        self.last_tau_status = Some(merged);

        if let Some(w) = self.acc_wake.as_mut() {
            match snap.connect_standby {
                Some(TAU_CONNECT_STANDBY | TAU_CONNECT_DISCONNECTED) => {
                    w.tau = TauWakeReadiness::NotReady {
                        status_rechecked: w.tau.status_rechecked(),
                    };
                }
                Some(TAU_CONNECT_CONNECTED) => {
                    let qualifies = w.tau.saw_not_ready()
                        || w.saw_bose_boot_transient
                        || now_ms
                            >= w.started_ms
                                .saturating_add(TAU_PREWAKE_MIN_CONNECT_ELAPSED_MS);
                    if qualifies && !matches!(w.tau, TauWakeReadiness::Ready { .. }) {
                        w.tau = TauWakeReadiness::Ready {
                            at_ms: now_ms,
                            saw_not_ready: w.tau.saw_not_ready(),
                            status_rechecked: w.tau.status_rechecked(),
                        };
                    }
                }
                _ => {}
            }
        }

        match snap.connect_standby {
            Some(TAU_CONNECT_DISCONNECTED) => {
                self.tau_session_ready = false;
            }
            Some(TAU_CONNECT_CONNECTED) if audio_allowed => {
                let wake_ready = self
                    .acc_wake
                    .map_or(true, |w| matches!(w.tau, TauWakeReadiness::Ready { .. }));
                if wake_ready {
                    self.tau_session_ready = true;
                }
            }
            _ => {}
        }
        changed
    }

    /// Emit a one-shot read-only TAU status query (`0x01D5 [0x95, 0x01]`) while an explicitly
    /// sleeping (`Standby`/`Disconnected`) TAU is waking post-ACC. Never opens a mute bracket.
    pub fn wake_status_probe(&mut self, now_ms: u64) -> Option<HwBusCommand> {
        if !matches!(self.phase, TauRoutePhase::AwaitingReady) || self.wait_started_ms.is_none() {
            return None;
        }
        let wake = self.acc_wake.as_mut()?;
        if now_ms < wake.probe_at_ms()? || now_ms >= wake.route_ready_at_ms() {
            return None;
        }
        if let TauWakeReadiness::NotReady {
            ref mut status_rechecked,
        } = wake.tau
        {
            *status_rechecked = true;
            return Some(HwBusCommand::TauQueryStatus);
        }
        None
    }

    /// Ingest a decoded `0x019D` (`SoundSelect_Status`, CAN0 `0x419`) frame.
    /// Returns `(status_changed, newly_confirmed)`.
    pub fn on_sound_select_status(
        &mut self,
        snap: SoundSelectStatusSnapshot,
        audio_allowed: bool,
    ) -> (bool, bool) {
        self.on_sound_select_status_at(snap, 0, audio_allowed)
    }

    pub(crate) fn on_sound_select_status_at(
        &mut self,
        snap: SoundSelectStatusSnapshot,
        now_ms: u64,
        audio_allowed: bool,
    ) -> (bool, bool) {
        let changed = self.last_sound_select.map_or(true, |prev| {
            prev.active_src != snap.active_src
                || prev.interrupt_idx != snap.interrupt_idx
                || prev.ducking_state != snap.ducking_state
        });
        self.last_sound_select = Some(snap);

        let newly_confirmed = if self.media_route.explicit_input().is_some() {
            self.confirm_source(snap.active_src, now_ms)
        } else if snap.active_src == self.media.source_index() {
            self.phase.mark_confirmed()
        } else {
            false
        };
        if audio_allowed && !self.is_explicitly_disconnected() {
            let cold_boot_active = self.acc_wake.is_none()
                && !self.last_tau_status.is_some_and(|s| s.is_not_ready())
                && snap.active_src != AUDIO_SRC_NONE;
            if newly_confirmed || cold_boot_active {
                self.tau_session_ready = true;
            }
        }
        (changed, newly_confirmed)
    }

    /// Confirm closed-loop routing from a post-`SourceSelect` non-zero `0x019B` (`AmpStatus2`)
    /// volume frame (`volume > 0 && event_mute != Some(true)`), and corroborate cold-boot TAU
    /// presence when `0x0195` is not reporting `Standby`/`Disconnected`.
    pub fn on_amp_status2_ack(&mut self, st: AmpStatus2Snapshot, audio_allowed: bool) -> bool {
        let confirmed = if st.volume.is_some_and(|v| v > 0) && st.event_mute != Some(true) {
            // An explicit switch requires a source reply even if the amplifier is active.
            self.changed_from.is_none()
                && self.media_route.explicit_input().is_none()
                && self.phase.mark_confirmed()
        } else {
            false
        };
        if audio_allowed && !self.is_explicitly_disconnected() {
            let cold_boot_vol = self.acc_wake.is_none()
                && !self.last_tau_status.is_some_and(|s| s.is_not_ready())
                && st.volume.is_some_and(|v| v > 0);
            if confirmed || cold_boot_vol {
                self.tau_session_ready = true;
            }
        }
        confirmed
    }

    /// Arm a post-PreWake / post-Quiesce ACC-ON wake window where TAU and the Bose external amp
    /// may have been powered off and are now cold-booting on MS-CAN.
    pub fn on_acc_wake(&mut self, now_ms: u64, bose_expected: bool) {
        self.phase = TauRoutePhase::AwaitingReady;
        // A pre-shutdown source or connection snapshot does not describe the newly powered
        // radio. Keep `cached_last_mode` and `wait_started_ms` (VBS readiness) across ACC.
        self.last_tau_status = None;
        self.last_sound_select = None;
        self.late_bose_reroute_used = false;
        self.last_route_tx_ms = None;
        self.clear_media_input();
        self.acc_wake = Some(AccWakeWindow {
            started_ms: now_ms,
            bose_expected,
            saw_bose_boot_transient: false,
            pending_bose_false_drop: false,
            bose_ready_at_ms: None,
            tau: TauWakeReadiness::Unknown,
        });
    }

    /// Cancel any in-flight spaced TX queue, pending retries, transient `bose=false` drop, or
    /// late-Bose re-route when ACC drops OFF / SafeShutdown begins.
    pub fn on_acc_off(&mut self) {
        self.clear_media_input();
        self.phase = match std::mem::take(&mut self.phase) {
            TauRoutePhase::AwaitingReady => TauRoutePhase::AwaitingReady,
            TauRoutePhase::TransmittingSequence(st) => match st.prior_routed_at_ms {
                None => TauRoutePhase::AwaitingReady,
                Some(routed_at_ms) if st.confirmed => TauRoutePhase::Confirmed {
                    routed_at_ms,
                    late_bose_reroute_at_ms: None,
                },
                Some(routed_at_ms) => TauRoutePhase::RoutedAwaitingAck {
                    routed_at_ms,
                    first_attempt_started_ms: st.first_attempt_started_ms,
                    next_retry_idx: st.next_retry_idx,
                    next_retry_at_ms: None,
                    late_bose_reroute_at_ms: None,
                },
            },
            TauRoutePhase::RoutedAwaitingAck {
                routed_at_ms,
                first_attempt_started_ms,
                next_retry_idx,
                ..
            } => TauRoutePhase::RoutedAwaitingAck {
                routed_at_ms,
                first_attempt_started_ms,
                next_retry_idx,
                next_retry_at_ms: None,
                late_bose_reroute_at_ms: None,
            },
            TauRoutePhase::Confirmed { routed_at_ms, .. } => TauRoutePhase::Confirmed {
                routed_at_ms,
                late_bose_reroute_at_ms: None,
            },
        };
        if let Some(w) = self.acc_wake.as_mut() {
            w.pending_bose_false_drop = false;
        }
    }

    /// Ingest a hardware `0x019c` (`AmpTrim { bose_amp }`) event.
    pub fn on_amp_trim(
        &mut self,
        bose_amp: bool,
        current_bose: bool,
        audio_allowed: bool,
        now_ms: u64,
    ) -> AmpTrimDecision {
        if !bose_amp {
            if let Some(w) = self.acc_wake.as_mut() {
                if audio_allowed
                    && w.bose_expected
                    && w.bose_ready_at_ms.is_none()
                    && now_ms < w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS)
                {
                    let first_deferred = !w.saw_bose_boot_transient;
                    w.saw_bose_boot_transient = true;
                    w.pending_bose_false_drop = true;
                    return AmpTrimDecision::DeferredPrewakeBoot { first_deferred };
                }
                w.pending_bose_false_drop = false;
            }
            return AmpTrimDecision::Apply;
        }

        let route_already_started = !matches!(self.phase, TauRoutePhase::AwaitingReady);
        let reroute_at = now_ms.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS);
        if let Some(w) = self.acc_wake.as_mut() {
            w.pending_bose_false_drop = false;
            let qualifies = w.saw_bose_boot_transient
                || now_ms >= w.started_ms.saturating_add(TAU_PREWAKE_BOSE_MIN_ELAPSED_MS);
            if qualifies {
                w.bose_expected = true;
                let first_bose_ready = w.bose_ready_at_ms.is_none();
                w.bose_ready_at_ms.get_or_insert(now_ms);
                if route_already_started
                    && audio_allowed
                    && (first_bose_ready || !current_bose)
                    && !self.late_bose_reroute_used
                    && self.phase.schedule_late_bose_reroute(reroute_at)
                {
                    self.late_bose_reroute_used = true;
                }
            }
        } else if !current_bose
            && route_already_started
            && audio_allowed
            && !self.late_bose_reroute_used
            && self.phase.schedule_late_bose_reroute(reroute_at)
        {
            self.late_bose_reroute_used = true;
        }
        AmpTrimDecision::Apply
    }

    /// Returns `true` once the `2,000 ms` post-ACC suppression window elapses with an earlier
    /// `AmpTrim { bose_amp: false }` still unrefuted.
    pub fn poll_bose_transient_expiry(&mut self, now_ms: u64, audio_allowed: bool) -> bool {
        if !audio_allowed {
            return false;
        }
        let Some(w) = self.acc_wake.as_mut() else {
            return false;
        };
        if w.pending_bose_false_drop
            && now_ms >= w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS)
        {
            w.pending_bose_false_drop = false;
            w.bose_expected = false;
            return true;
        }
        false
    }
}
