// SPDX-License-Identifier: GPL-3.0-or-later
//! Native FM scheduling. The guest owns the desired source. The hardware owns
//! the reported station. Command acceptance alone never fabricates a frequency.

use super::types::{err_ack, ok_ack, EngineStepOutput};
use super::MzdCoreEngine;
use crate::audio::{MediaInput, TauRouteEmission, TAU_ROUTE_CMD_SPACING_MS};
use crate::bus::{format_hex_bytes, FmChannelSnapshot, FmChannelStatus, HwBusCommand};
use mzd_protocol::{
    AckStatus, AudioStream, HalAck, HalEvent, RadioBand, TunerState, VehicleRegion,
};

// Covers the last 4.2s route retry, its mute bracket and a tuner status cycle.
const FM_ACQUIRE_TIMEOUT_MS: u64 = 5_800;

#[derive(Debug, Clone, Copy)]
pub(super) enum Request {
    Tune { band: RadioBand, freq_khz: u32 },
    Seek { up: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FmObserved {
    pub(super) freq_khz: u32,
    pub(super) observed_ms: u64,
}

/// Only one station acquisition or CMU release can be in flight. A release
/// gets its own bounded confirmation window once the foreground is available.
#[derive(Debug, Clone, Copy, Default)]
pub(super) enum FmPhase {
    #[default]
    Released,
    Tuning(FmRequest),
    Tuned,
    ReleaseDeferred,
    Releasing {
        deadline_ms: u64,
    },
    Lost,
}

impl FmPhase {
    pub(super) fn next_deadline_ms(self, now_ms: u64, can_dispatch: bool) -> Option<u64> {
        match self {
            Self::Tuning(req) => Some(req.next_deadline_ms(now_ms, can_dispatch)),
            Self::Releasing { deadline_ms } => Some(deadline_ms),
            Self::ReleaseDeferred | Self::Lost | Self::Released | Self::Tuned => None,
        }
    }

    fn state(self) -> TunerState {
        match self {
            Self::Released => TunerState::Released,
            Self::Tuning(_) => TunerState::Tuning,
            Self::Tuned => TunerState::Tuned,
            Self::ReleaseDeferred | Self::Releasing { .. } => TunerState::Releasing,
            Self::Lost => TunerState::Lost,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FmRequest {
    cmd: HwBusCommand,
    send_after_ms: u64,
    sent_ms: Option<u64>,
    deadline_ms: u64,
    stale: u32,
    received: u32,
    last: Option<(FmChannelSnapshot, &'static str)>,
}

impl FmRequest {
    fn feedback(&self) -> String {
        let mut summary = format!(
            "sent={} stale={} rx0198={}",
            self.sent_ms.is_some(),
            self.stale,
            self.received
        );
        if let Some((report, disposition)) = self.last {
            let n = usize::from(report.raw_len).min(report.header.len());
            summary.push_str(&format!(
                " len={} header={} {:?} {disposition}",
                report.raw_len,
                format_hex_bytes(&report.header[..n]),
                report.status,
            ));
        }
        summary
    }

    pub(super) fn next_deadline_ms(self, now_ms: u64, can_dispatch: bool) -> u64 {
        if self.sent_ms.is_none() {
            if self.send_after_ms > now_ms {
                self.send_after_ms.min(self.deadline_ms)
            } else if can_dispatch {
                now_ms.saturating_add(1).min(self.deadline_ms)
            } else {
                self.deadline_ms
            }
        } else {
            self.deadline_ms
        }
    }
}

impl MzdCoreEngine {
    /// The current direct-control encoder is bench-verified on the NA grid only.
    /// Never infer a live channel grid from an unknown region or the CMU firmware.
    pub fn enable_live_fm(&mut self) -> bool {
        self.tuner.bus_tx_enabled = self.cfg.boot.live_usb
            && self.cfg.bose_amp
            && !self.cfg.allow_sim_inject
            && self.cfg.region == VehicleRegion::NorthAmerica;
        if self.tuner.bus_tx_enabled {
            self.tuner.clear_hardware_station();
        }
        self.tuner.bus_tx_enabled
    }

    pub(super) fn live_fm_enabled(&self) -> bool {
        self.tuner.bus_tx_enabled && self.audio.is_bose()
    }

    pub(super) fn fm_next_deadline_ms(&self, now_ms: u64) -> Option<u64> {
        let can_dispatch = self.fm_confirmed()
            && self.media_foreground()
            && self.radio_ready(now_ms)
            && !self.dual_rev.is_effective_reverse();
        self.fm_phase.next_deadline_ms(now_ms, can_dispatch)
    }

    pub(super) fn on_amp_trim_changed(&mut self, prev_bose: bool, out: &mut EngineStepOutput) {
        if prev_bose == self.audio.is_bose() {
            return;
        }
        out.broadcast_hello = true;
        if !self.tuner.bus_tx_enabled {
            return;
        }
        if !self.audio.is_bose() {
            self.audio.tau_gate.demote_fm_route();
            self.forget_station(out);
            self.fm_phase = FmPhase::Released;
        }
        out.hal_events.push(self.tuner_state_event());
    }

    pub(super) fn tuner_state_event(&self) -> HalEvent {
        let state = if self.live_fm_enabled() || self.cfg.allow_sim_inject {
            self.fm_phase.state()
        } else {
            TunerState::Unavailable
        };
        HalEvent::TunerState {
            state,
            freq_khz: if state == TunerState::Tuned {
                self.tuner.freq_khz
            } else {
                0
            },
        }
    }

    pub(super) fn set_fm_phase(&mut self, phase: FmPhase, out: &mut EngineStepOutput) {
        self.fm_phase = phase;
        out.hal_events.push(self.tuner_state_event());
    }

    fn radio_ready(&self, now_ms: u64) -> bool {
        // The CLI's boot default alone is not evidence that the amp is Bose.
        self.audio.is_bose()
            && self.audio_sync.amp_trim_logged()
            && !self.audio.tau_gate.has_pending_bose_transient()
            && self.is_tau_audio_allowed()
            && self.guest.hal_ready()
            && self.telem.is_vip_alive(now_ms)
            && self.audio.tau_gate.is_routed()
            && self.audio.tau_gate.is_tau_connected()
    }

    fn media_foreground(&self) -> bool {
        self.audio.active_stream() == AudioStream::Media
            && self.audio.tau_router.matches_stream(AudioStream::Media)
    }

    pub(super) fn fm_confirmed(&self) -> bool {
        self.audio.tau_gate.native_fm_input() == MediaInput::Fm
            && self.audio.tau_gate.is_route_confirmed()
            && !self.audio.tau_gate.has_pending_tx()
    }

    pub(super) fn radio_command(
        &mut self,
        request: Request,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Request::Tune { band, freq_khz } = request {
            if !band.is_valid_frequency(self.cfg.region, freq_khz) {
                return err_ack(AckStatus::InvalidValue, "invalid radio frequency");
            }
        }
        if !self.cfg.allow_sim_inject {
            if !self.live_fm_enabled() {
                return err_ack(AckStatus::DisabledByPolicy, "native FM disabled");
            }
            if self.dual_rev.is_effective_reverse() {
                return err_ack(AckStatus::InhibitedByReverse, "radio inhibited in Reverse");
            }
            if !self.radio_ready(now_ms) || !self.media_foreground() {
                return err_ack(
                    AckStatus::BlockedByInterlock,
                    "TAU unavailable or prompt active",
                );
            }
            if matches!(request, Request::Seek { .. }) && !self.fm_station_active() {
                return err_ack(
                    AckStatus::BlockedByInterlock,
                    "seek requires a tuned FM source",
                );
            }
            if let Request::Tune { band, freq_khz } = request {
                if self.fm_station_active()
                    && self.tuner.band == band
                    && self.tuner.freq_khz == freq_khz
                    && self.fm_observed.is_some_and(|obs| obs.freq_khz == freq_khz)
                {
                    out.hal_events.push(self.tuner_state_event());
                    out.hal_events.push(self.tuner.to_hal_event());
                    return ok_ack("FM station already active", false);
                }
            }
        }
        let cmd = match request {
            Request::Tune { band, freq_khz } if self.tuner.bus_tx_enabled => {
                if band != RadioBand::Fm {
                    return err_ack(AckStatus::Unsupported, "live tuner supports FM only");
                }
                Some(HwBusCommand::RadioDirectTune {
                    band,
                    freq_khz,
                    hd_channel: 1,
                })
            }
            Request::Seek { up } if self.tuner.bus_tx_enabled => {
                Some(HwBusCommand::RadioSeek { up })
            }
            Request::Tune { band, freq_khz } => {
                if let Err(status) = self.tuner.tune(band, freq_khz, 1) {
                    return err_ack(status, "unsupported radio band or grid");
                }
                None
            }
            Request::Seek { up } => {
                self.tuner.seek(up);
                None
            }
        };
        if let Some(cmd) = cmd {
            // Coalesce a burst of dial detents into the latest target. Delayed
            // reports from superseded requests cannot confirm the replacement.
            self.audio
                .tau_gate
                .retry_unconfirmed_input(MediaInput::Fm, now_ms);
            let request = FmRequest {
                cmd,
                send_after_ms: now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS),
                sent_ms: None,
                deadline_ms: now_ms.saturating_add(FM_ACQUIRE_TIMEOUT_MS),
                stale: 0,
                received: 0,
                last: None,
            };
            self.set_fm_phase(FmPhase::Tuning(request), out);
            ok_ack("FM request queued, awaiting tuner status", false)
        } else if self.cfg.allow_sim_inject {
            out.hal_events.push(self.tuner.to_hal_event());
            self.set_fm_phase(FmPhase::Tuned, out);
            ok_ack(
                "simulated tuner updated",
                matches!(request, Request::Tune { .. }),
            )
        } else {
            err_ack(AckStatus::DisabledByPolicy, "tuner command unavailable")
        }
    }

    fn fm_selected(&self) -> bool {
        matches!(self.fm_phase, FmPhase::Tuning(_) | FmPhase::Tuned)
    }

    pub(super) fn fm_station_active(&self) -> bool {
        matches!(self.fm_phase, FmPhase::Tuned) && self.fm_confirmed()
    }

    fn forget_station(&mut self, out: &mut EngineStepOutput) {
        self.fm_observed = None;
        self.audio.tau_gate.return_prompt_to_cmu();
        if self.tuner.freq_khz != 0 {
            self.tuner.clear_hardware_station();
            out.hal_events.push(self.tuner.to_hal_event());
        }
    }

    pub(super) fn abandon_fm(&mut self, out: &mut EngineStepOutput) {
        if self.tuner.bus_tx_enabled && !matches!(self.fm_phase, FmPhase::Released | FmPhase::Lost)
        {
            self.forget_station(out);
            self.set_fm_phase(FmPhase::Lost, out);
        }
    }

    pub(super) fn release_tuner(&mut self, now_ms: u64, out: &mut EngineStepOutput) -> HalAck {
        if self.cfg.allow_sim_inject {
            self.forget_station(out);
            self.set_fm_phase(FmPhase::Released, out);
            return ok_ack("simulated tuner released", false);
        }
        if !self.live_fm_enabled() {
            return err_ack(AckStatus::DisabledByPolicy, "native FM disabled");
        }
        if matches!(
            self.fm_phase,
            FmPhase::ReleaseDeferred | FmPhase::Releasing { .. }
        ) {
            return ok_ack("tuner release already in progress", false);
        }
        let already_cmu = self.audio.tau_gate.cmu_already_selected();
        if !already_cmu && !self.radio_ready(now_ms) {
            return err_ack(AckStatus::BlockedByInterlock, "TAU unavailable");
        }
        self.forget_station(out);
        if already_cmu {
            // No FM source-select reached the bus, or CMU was already confirmed.
            self.set_fm_phase(FmPhase::Released, out);
        } else {
            self.set_fm_phase(FmPhase::ReleaseDeferred, out);
        }
        ok_ack("tuner release accepted", false)
    }

    fn poll_release(
        &mut self,
        ready: bool,
        can_switch: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if !matches!(
            self.fm_phase,
            FmPhase::ReleaseDeferred | FmPhase::Releasing { .. }
        ) {
            return;
        }
        if !ready {
            self.abandon_fm(out);
        } else if !can_switch {
            self.fm_phase = FmPhase::ReleaseDeferred;
        } else if self.audio.tau_gate.cmu_already_selected() {
            self.set_fm_phase(FmPhase::Released, out);
        } else if let FmPhase::Releasing { deadline_ms } = self.fm_phase {
            if now_ms >= deadline_ms {
                self.flight
                    .record(now_ms, "radio", "CMU return unconfirmed");
                self.abandon_fm(out);
            }
        } else {
            self.audio
                .tau_gate
                .retry_unconfirmed_input(MediaInput::Cmu, now_ms);
            self.fm_phase = FmPhase::Releasing {
                deadline_ms: now_ms.saturating_add(FM_ACQUIRE_TIMEOUT_MS),
            };
        }
    }

    pub(super) fn poll_audio_route(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Option<TauRouteEmission> {
        let allowed = self.is_tau_audio_allowed();
        if !self.live_fm_enabled() {
            return self.audio.tau_gate.poll_route_detailed(now_ms, allowed);
        }
        let ready = self.radio_ready(now_ms);
        let reversing = self.dual_rev.is_effective_reverse();
        let acquiring = matches!(self.fm_phase, FmPhase::Tuning(_));
        let interrupted = if !ready {
            Some("unavailable")
        } else if self.media_foreground() && self.audio.tau_gate.fm_confirmation_lost(now_ms) {
            Some("source_lost")
        } else if reversing && acquiring {
            Some("reverse")
        } else if matches!(self.fm_phase, FmPhase::Tuning(req) if now_ms >= req.deadline_ms) {
            Some("timeout")
        } else {
            None
        };
        if let Some(reason) = interrupted.filter(|_| self.fm_selected()) {
            let feedback = match self.fm_phase {
                FmPhase::Tuning(req) => req.feedback(),
                _ => String::new(),
            };
            self.flight.record(
                now_ms,
                "radio",
                &format!("FM fallback to CMU reason={reason} {feedback}"),
            );
            self.abandon_fm(out);
        }
        let target = if self.fm_selected() {
            MediaInput::Fm
        } else {
            MediaInput::Cmu
        };
        let can_switch = ready && !reversing && self.media_foreground();
        self.poll_release(ready, can_switch, now_ms, out);
        let emission = self
            .audio
            .tau_gate
            .poll_media_route(now_ms, allowed, can_switch, target);
        if can_switch && self.fm_confirmed() {
            let _ = self.try_confirm_observed_fm(now_ms, out);
        }
        if can_switch && self.fm_confirmed() && emission.is_none() {
            if let FmPhase::Tuning(request) = &mut self.fm_phase {
                if request.sent_ms.is_none() && now_ms >= request.send_after_ms {
                    request.sent_ms = Some(now_ms);
                    self.fm_observed = None;
                    out.bus_tx.push(request.cmd);
                    let cmd = request.cmd;
                    let wire = self.format_bus_tx_suffix(cmd);
                    self.flight
                        .record(now_ms, "radio", &format!("FM dispatch {cmd:?}{wire}"));
                }
            }
        }
        emission
    }

    fn decode_fm_step(&self, status: FmChannelStatus) -> Result<u32, &'static str> {
        let FmChannelStatus::StableStep(step) = status else {
            return Err("filtered");
        };
        let (min, max, spacing) = RadioBand::Fm.region_grid(self.cfg.region);
        let khz = min + u32::from(step.checked_sub(1).ok_or("zero_step")?) * spacing;
        if khz > max {
            return Err("out_of_grid");
        }
        Ok(khz)
    }

    fn matching_station(
        &self,
        cmd: HwBusCommand,
        decoded: Result<u32, &'static str>,
        now_ms: u64,
    ) -> Result<u32, &'static str> {
        if !self.fm_confirmed()
            || !self.media_foreground()
            || !self.radio_ready(now_ms)
            || self.dual_rev.is_effective_reverse()
        {
            return Err("route_unavailable");
        }
        let khz = decoded?;
        match cmd {
            HwBusCommand::RadioDirectTune { freq_khz, .. } if freq_khz == khz => Ok(khz),
            HwBusCommand::RadioSeek { .. } if khz != self.tuner.freq_khz => Ok(khz),
            _ => Err("mismatch"),
        }
    }

    fn confirm_fm_tuned(
        &mut self,
        khz: u32,
        request: FmRequest,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.tuner.clear_hardware_station();
        self.tuner.freq_khz = khz;
        self.set_fm_phase(FmPhase::Tuned, out);
        self.flight.record(
            now_ms,
            "radio",
            &format!("FM confirmed khz={khz} {}", request.feedback()),
        );
        out.hal_events.push(self.tuner.to_hal_event());
    }

    pub(super) fn try_confirm_observed_fm(
        &mut self,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> bool {
        let FmPhase::Tuning(request) = self.fm_phase else {
            return false;
        };
        if request.sent_ms.is_some() || now_ms >= request.deadline_ms {
            return false;
        }
        let HwBusCommand::RadioDirectTune { freq_khz, .. } = request.cmd else {
            return false;
        };
        let Some(obs) = self.fm_observed else {
            return false;
        };
        if obs.freq_khz != freq_khz
            || !self
                .audio
                .tau_gate
                .fm_select_sent_ms()
                .is_some_and(|sent| obs.observed_ms >= sent)
        {
            return false;
        }
        if !self.fm_confirmed()
            || !self.media_foreground()
            || !self.radio_ready(now_ms)
            || self.dual_rev.is_effective_reverse()
        {
            return false;
        }
        self.confirm_fm_tuned(freq_khz, request, now_ms, out);
        true
    }

    pub(super) fn on_radio_stereo(&mut self, stereo: bool, out: &mut EngineStepOutput) {
        if self.fm_station_active() && self.tuner.stereo != stereo {
            self.tuner.stereo = stereo;
            out.hal_events.push(self.tuner.to_hal_event());
        }
    }

    pub(super) fn on_fm_channel(
        &mut self,
        report: FmChannelSnapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let decoded = self.decode_fm_step(report.status);
        self.fm_observed = decoded.ok().map(|freq_khz| FmObserved {
            freq_khz,
            observed_ms: now_ms,
        });
        let FmPhase::Tuning(mut request) = self.fm_phase else {
            return;
        };
        let post_cmd = request.sent_ms.is_some_and(|sent| now_ms >= sent);
        let post_fm_select = matches!(request.cmd, HwBusCommand::RadioDirectTune { .. })
            && self
                .audio
                .tau_gate
                .fm_select_sent_ms()
                .is_some_and(|sent| now_ms >= sent);
        let result = if post_cmd || post_fm_select {
            request.received = request.received.saturating_add(1);
            if now_ms >= request.deadline_ms {
                Err("expired")
            } else {
                self.matching_station(request.cmd, decoded, now_ms)
            }
        } else {
            request.stale = request.stale.saturating_add(1);
            Err("pre_dispatch")
        };
        request.last = Some((report, result.err().unwrap_or("matched")));
        let Ok(khz) = result else {
            // Bound recorder usage even if the tuner floods repeated updates.
            // The final disposition is also recorded on fallback.
            if request.received == 1 {
                self.flight.record(
                    now_ms,
                    "radio",
                    &format!("FM first reply {}", request.feedback()),
                );
            }
            self.fm_phase = FmPhase::Tuning(request);
            return;
        };
        self.confirm_fm_tuned(khz, request, now_ms, out);
    }

    pub(super) fn on_audio_acc_off(&mut self) {
        self.audio.tau_gate.on_acc_off();
        self.fm_observed = None;
    }

    pub(super) fn on_audio_acc_wake(&mut self, now_ms: u64) {
        self.audio.on_acc_wake(now_ms);
        self.fm_observed = None;
    }
}
