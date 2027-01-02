// SPDX-License-Identifier: GPL-3.0-or-later
//! Entertainment source ownership, disc polling and tuner commands.
use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use super::types::{err_ack, ok_ack};
use crate::audio::TauMediaInput;
use crate::bus::HwBusCommand;
use crate::bus::HwBusEvent;
use crate::radio_search::TunerMode;
use mzd_protocol::{AckStatus, HdRadioCommand, MediaSource, RadioBand};
use mzd_protocol::{DiscCommand, DiscDrive, HalAck, RadioSearchCommand};
impl MzdCoreEngine {
    pub(super) fn handle_media_report(
        &mut self,
        ev: &HwBusEvent,
        t: u64,
        o: &mut EngineStepOutput,
    ) {
        match ev {
            HwBusEvent::Disc(report) => {
                let before = self.disc.state().drive;
                self.disc.on_report(report, t);
                let disc = self.disc.state();
                if disc.drive != before {
                    self.flight.record(
                        t,
                        "disc",
                        &format!(
                            "drive={:?} fault={:?} kind={:?}",
                            disc.drive, disc.fault, disc.kind
                        ),
                    );
                }
                self.note_disc(t);
            }
            HwBusEvent::HdRadio(report) => self.hd_radio.on_report(report, t),
            HwBusEvent::TunerChannel {
                band,
                channel,
                mode,
                name,
            } => {
                if self.radio_search.needs_tuning() {
                    return;
                }
                if !self.radio_search.is_listing() {
                    let settled = *mode == TunerMode::Settled;
                    let is_other = self.tuner.on_channel(*band, *channel, settled);
                    if is_other {
                        self.hd_radio.on_tuned(false, 1, t);
                    }
                    if self.tuner.on_name(*band, *channel, name) || is_other {
                        o.hal_events.push(self.tuner.to_hal_event());
                    }
                }
                self.radio_search.on_tuner(*mode, *channel, t);
            }
            HwBusEvent::ListedStation(station) => {
                let region = self.cfg.region;
                self.radio_search.on_station(station, region, t);
            }
            HwBusEvent::TunerRaw(message) => self.flight.record(t, "radio", message),
            _ => unreachable!("unexpected media report"),
        }
    }

    pub(super) fn handle_media_disc(&mut self, cmd: DiscCommand, t: u64) -> HalAck {
        if !self.is_tau_audio_allowed() {
            err_ack(
                AckStatus::BlockedByInterlock,
                "the CD drive requires ignition on",
            )
        } else {
            let result = match &mut self.virtual_media {
                Some(m) => m.disc.command(cmd, t),
                None => self.disc.command(cmd, t),
            };
            match result {
                Ok(()) => ok_ack("sent to the CD drive", false),
                Err((status, why)) => err_ack(status, why),
            }
        }
    }

    pub(super) fn handle_media_source(&mut self, source: MediaSource, cid: u64, t: u64) -> HalAck {
        if !self.is_tau_audio_allowed() {
            err_ack(
                AckStatus::BlockedByInterlock,
                "media source requires ignition on",
            )
        } else if source == MediaSource::Disc
            && self
                .virtual_media
                .as_ref()
                .map_or_else(|| self.disc.state(), |m| m.disc.state())
                .drive
                != DiscDrive::Ready
        {
            err_ack(AckStatus::BlockedByInterlock, "no disc that can be played")
        } else {
            // Same ownership rule as `SetBacklightScale`: a one-shot `mzdctl` next to a
            // primary Guest does not own its choice, so exiting does not undo it.
            let owns = cid != 0 && self.guest.primary_guest_id().map_or(true, |id| id == cid);
            self.media_source_owner_id = (owns && source != MediaSource::Guest).then_some(cid);
            self.set_media_source(source, t);
            ok_ack("media source updated", false)
        }
    }

    pub(super) fn handle_media_search(
        &mut self,
        cmd: RadioSearchCommand,
        t: u64,
        o: &mut EngineStepOutput,
    ) -> HalAck {
        let playing = self.playing_tuner();
        if cmd == RadioSearchCommand::Scan && self.radio_search.is_listing() {
            self.tune_back(t, o);
        }
        match self.radio_search.command(cmd, playing, t) {
            Ok(()) => {
                // At once: the next command may take the amplifier away from the tuner.
                self.send_radio_search(t, o);
                ok_ack("sent to the tuner", false)
            }
            Err((status, why)) => err_ack(status, why),
        }
    }

    pub(super) fn handle_media_seek(
        &mut self,
        up: bool,
        t: u64,
        o: &mut EngineStepOutput,
    ) -> HalAck {
        if self.radio_search.is_listing() {
            // From the station that was playing, not from where the tuner is.
            self.tune_back(t, o);
        }
        self.end_radio_search(t, o);
        if self.seek_radio(up, t, o) {
            self.radio_search.on_seek(t);
        }
        ok_ack("seek issued", false)
    }

    /// Choose what the amplifier plays as entertainment; `tau_gate` switches it on its next poll.
    pub(super) fn set_media_source(&mut self, source: MediaSource, now_ms: u64) {
        let input = match source {
            MediaSource::Guest => TauMediaInput::CmuMedia,
            MediaSource::Disc => TauMediaInput::Disc,
            MediaSource::Aux => TauMediaInput::Aux,
            MediaSource::Tuner => TauMediaInput::Tuner {
                band: self.tuner.band,
                freq_khz: self.tuner.freq_known.then_some(self.tuner.freq_khz),
                hd_channel: self.tuner.hd_channel,
            },
        };
        self.flight
            .record(now_ms, "audio", &format!("media_source={}", input.label()));
        self.audio.set_media_input(input);
    }

    /// Back to the Guest's own media: the Guest that chose another source is gone, or what played is.
    pub(super) fn release_media_source(&mut self, now_ms: u64) {
        self.media_source_owner_id = None;
        if !self.audio.tau_gate.media_input().is_guest() {
            self.set_media_source(MediaSource::Guest, now_ms);
        }
    }

    /// The CD drive has its turn last: nothing waits for it, and it gets at most one request.
    pub(super) fn sync_disc(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let powered = self.guest.hal_ready() && self.is_tau_audio_allowed();
        if let Some(m) = &mut self.virtual_media {
            out.hal_events.extend(m.disc.tick(now_ms, powered));
            if self.audio.tau_gate.media_input() == TauMediaInput::Disc
                && !matches!(
                    m.disc.state().drive,
                    mzd_protocol::DiscDrive::Loading | mzd_protocol::DiscDrive::Ready
                )
            {
                self.release_media_source(now_ms);
            }
            return;
        }
        let (events, request) = self.disc.tick(now_ms, powered);
        self.note_disc(now_ms);
        out.hal_events.extend(events);
        out.bus_tx.extend(request.map(HwBusCommand::Disc));
        if self.audio.tau_gate.media_input() == TauMediaInput::Disc && self.disc.is_gone(now_ms) {
            self.release_media_source(now_ms);
        }
    }

    pub(super) fn note_disc(&mut self, now_ms: u64) {
        for note in self.disc.take_notes() {
            self.flight.record(now_ms, "disc", &note);
        }
    }

    /// Before HD Radio, which follows the station.
    pub(super) fn sync_radio_search(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let playing = self.playing_tuner();
        if let Some(m) = &mut self.virtual_media {
            out.hal_events
                .extend(m.tick(&mut self.tuner, &mut self.radio_search, now_ms));
        }
        let event = self.radio_search.tick(now_ms, playing);
        self.send_radio_search(now_ms, out);
        if self.radio_search.take_needs_tuning() {
            self.tune_back(now_ms, out);
        }
        if self.radio_search.take_needs_seek() {
            self.seek_radio(true, now_ms, out);
        }
        out.hal_events.extend(event);
        for note in self.radio_search.take_notes() {
            self.flight.record(now_ms, "radio", &note);
        }
    }

    pub(super) fn send_radio_search(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let requests = self.radio_search.take_requests();
        if !self.is_tau_audio_allowed() {
            return;
        }
        for request in requests {
            if let Some(m) = &mut self.virtual_media {
                m.request(request, &mut self.radio_search, self.cfg.region, now_ms);
            }
            let m = HwBusCommand::RadioSearch(request);
            self.record_tau_stream_tx(now_ms, &[m]);
            out.bus_tx.push(m);
        }
    }

    /// Band of the tuner if one hears it.
    pub(super) fn playing_tuner(&self) -> Option<RadioBand> {
        let playing = self.audio.tau_gate.playing_tuner();
        playing.filter(|_| self.is_tau_audio_allowed())
    }

    /// HD Radio comes last as well, for the same reasons.
    pub(super) fn sync_hd_radio(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if !self.cfg.region.has_hd_radio() {
            return;
        }
        let powered = self.guest.hal_ready() && self.is_tau_audio_allowed();
        let playing = self.audio.tau_gate.selected_tuner();
        let digital = if let Some(m) = &mut self.virtual_media {
            out.hal_events
                .extend(m.hd.tick(now_ms, powered, playing == Some(RadioBand::Fm)));
            m.hd.digital_channel()
        } else {
            let (event, request) = self.hd_radio.tick(now_ms, powered, playing);
            for note in self.hd_radio.take_notes() {
                self.flight.record(now_ms, "hd", &note);
            }
            out.hal_events.extend(event);
            out.bus_tx.extend(request.map(HwBusCommand::HdRadio));
            self.hd_radio.digital_channel()
        };
        if digital != self.tuner.hd_subchannel {
            self.tuner.hd_subchannel = digital;
            out.hal_events.push(self.tuner.to_hal_event());
        }
    }

    pub(super) fn hd_radio_command(
        &mut self,
        cmd: HdRadioCommand,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Result<&'static str, (AckStatus, &'static str)> {
        if let Some(m) = &self.virtual_media {
            cmd.check(m.hd.state(), self.cfg.region)?;
        } else {
            self.hd_radio.check(cmd, self.cfg.region)?;
        }
        let rejected = |status| (status, "invalid radio frequency");
        match cmd {
            HdRadioCommand::Tune { freq_khz, channel } => {
                self.tune_radio(RadioBand::Fm, freq_khz, channel, now_ms, out)
                    .map_err(rejected)?;
                Ok("tuned")
            }
            HdRadioCommand::SetOn(on) => {
                self.hd_radio.set_on(on);
                if let Some(m) = &mut self.virtual_media {
                    m.hd.set_on(on, now_ms);
                }
                out.persistence.hw_prefs = true;
                if !on && self.tuner.hd_channel > 1 {
                    // Only HD1 has an analog sound that can take over.
                    self.tune_radio(RadioBand::Fm, self.tuner.freq_khz, 1, now_ms, out)
                        .map_err(rejected)?;
                }
                Ok("HD Radio setting stored")
            }
        }
    }

    /// To the station that was playing before the tuner began to look for others.
    pub(super) fn tune_back(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let (freq_khz, hd_channel) = self.tuner.last_station();
        let _ = self.tune_radio(self.tuner.band, freq_khz, hd_channel, now_ms, out);
    }

    /// Returns whether the tuner goes there by itself, which it does only while one hears it.
    pub(super) fn seek_radio(&mut self, up: bool, now_ms: u64, out: &mut EngineStepOutput) -> bool {
        self.tuner.seek(up);
        self.hd_radio.on_tuned(false, 1, now_ms);
        let audio_allowed = self.is_tau_audio_allowed();
        let next_khz = self.tuner.freq_khz;
        let seek_tx = self.audio.tau_gate.seek(up, next_khz, audio_allowed);
        let by_tuner = matches!(seek_tx, Some(HwBusCommand::RadioSeek { .. }));
        self.tuner.set_hardware_seek(by_tuner);
        if let Some(m) = &mut self.virtual_media {
            if by_tuner {
                m.seek(up, next_khz, now_ms);
            } else {
                m.tune(next_khz, 1, now_ms);
            }
        }
        if let Some(m) = seek_tx {
            self.record_tau_stream_tx(now_ms, &[m]);
            out.bus_tx.push(m);
        }
        out.hal_events.push(self.tuner.to_hal_event());
        by_tuner
    }

    /// Another station is chosen, so the tuner has to stop looking for one first.
    pub(super) fn end_radio_search(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.radio_search.stop();
        self.radio_search.take_needs_tuning();
        self.send_radio_search(now_ms, out);
    }

    /// Store the station and let the tuner play it, now or as soon as it is the media source.
    pub(super) fn tune_radio(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
        hd_channel: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> Result<(), AckStatus> {
        let before = (self.tuner.freq_known, self.tuner.band, self.tuner.freq_khz);
        self.tuner.tune(band, freq_khz, hd_channel)?;
        self.end_radio_search(now_ms, out);
        let same_station = before == (true, band, freq_khz);
        self.hd_radio.on_tuned(same_station, hd_channel, now_ms);
        if let Some(m) = &mut self.virtual_media {
            m.tune(freq_khz, hd_channel, now_ms);
        }
        let audio_allowed = self.is_tau_audio_allowed();
        let gate = &mut self.audio.tau_gate;
        if let Some(m) = gate.tune(band, freq_khz, hd_channel, audio_allowed) {
            self.record_tau_stream_tx(now_ms, &[m]);
            out.bus_tx.push(m);
        }
        out.hal_events.push(self.tuner.to_hal_event());
        Ok(())
    }
}
