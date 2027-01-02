// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware TAU/Bose external-amp status synchronization (`0x019c`, `0x019b`, `0x01aa`, `0x0245`)
//! and stream-router flush helpers for [`AudioController`].

use super::controller::{AmpStatus2Outcome, AudioController};
use super::{
    TauMediaInput, TauStreamSources, AUDIO_SRC_BTHF, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_RINGTONE_PROMPT,
};
use super::{
    AMP_BOOT_SETTLE_MS, AMP_MAX_VOLUME, FOCUS_SWITCH_AMP_GRACE_MS, MUTE_TYPE_SOFT, STICKY_LATCH_MS,
};
use crate::bus::{AmpStatus1Snapshot, AmpStatus2Snapshot, HwBusCommand};
use mzd_protocol::{AudioEqParam, AudioStream, VolumeEventOrigin, VolumeUiEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmpDelta {
    Unchanged,
    MuteOnly,
    VolumeChanged,
}

impl AudioController {
    pub fn set_bose_amp(&mut self, bose: bool) {
        if self.bose_amp == bose {
            return;
        }
        self.bose_amp = bose;
        let max = self.max_volume();
        self.volumes.media = self.volumes.media.min(max);
        self.volumes.remembered_media = self.volumes.remembered_media.min(max);
        self.volumes.nav = self.volumes.nav.min(max);
        self.volumes.ringtone = self.volumes.ringtone.min(max);
        self.volumes.call = self.volumes.call.min(max);
        if bose {
            self.eq.remove(&AudioEqParam::SpeedVolume);
            self.pending_eq_tx.remove(&AudioEqParam::SpeedVolume);
            self.eq.entry(AudioEqParam::Centerpoint).or_insert(0);
            self.eq.entry(AudioEqParam::Audiopilot).or_insert(0);
        } else {
            self.eq.remove(&AudioEqParam::Centerpoint);
            self.eq.remove(&AudioEqParam::Audiopilot);
            self.pending_eq_tx.remove(&AudioEqParam::Centerpoint);
            self.pending_eq_tx.remove(&AudioEqParam::Audiopilot);
            self.eq.entry(AudioEqParam::SpeedVolume).or_insert(0);
        }
    }

    /// Hydrate trim-applicable EQ fields from a decoded `0x019c` (`AmpStatus1Snapshot`) frame,
    /// suppressing stale in-flight pre-TX echoes inside `EQ_TX_SETTLE_MS` (`450 ms`).
    pub fn apply_amp_status1_eq(&mut self, snap: &AmpStatus1Snapshot, now_ms: u64) -> bool {
        let mut changed = false;
        let mut apply = |param: AudioEqParam, val: i8| {
            if !param.is_supported_on(self.bose_amp) {
                return;
            }
            let clamped = param.clamp(val);
            if let Some(&(target, deadline_ms)) = self.pending_eq_tx.get(&param) {
                if clamped == target {
                    self.pending_eq_tx.remove(&param);
                } else if now_ms < deadline_ms {
                    return;
                } else {
                    self.pending_eq_tx.remove(&param);
                }
            }
            if self.eq.get(&param).copied() != Some(clamped) {
                self.eq.insert(param, clamped);
                changed = true;
            }
        };
        if let Some(v) = snap.bass {
            apply(AudioEqParam::Bass, v);
        }
        if let Some(v) = snap.treble {
            apply(AudioEqParam::Treble, v);
        }
        if let Some(v) = snap.balance {
            apply(AudioEqParam::Balance, v);
        }
        if let Some(v) = snap.fade {
            apply(AudioEqParam::Fade, v);
        }
        if let Some(v) = snap.speed_volume {
            apply(AudioEqParam::SpeedVolume, v as i8);
        }
        if let Some(v) = snap.centerpoint {
            apply(AudioEqParam::Centerpoint, i8::from(v));
        }
        if let Some(v) = snap.audiopilot {
            apply(AudioEqParam::Audiopilot, i8::from(v));
        }
        changed
    }

    /// Hydrate independent prompt volumes from hardware VIP VolMgr `0x0245`
    /// (`[bthf_vol, ringtone_vol, navi_vol]`).
    pub fn on_prompt_volumes(&mut self, bthf_vol: u8, ringtone_vol: u8, navi_vol: u8) -> bool {
        let call = bthf_vol.min(AMP_MAX_VOLUME);
        let ring = ringtone_vol.min(AMP_MAX_VOLUME);
        let nav = navi_vol.min(AMP_MAX_VOLUME);
        let changed =
            self.volumes.call != call || self.volumes.ringtone != ring || self.volumes.nav != nav;
        self.volumes.call = call;
        self.volumes.ringtone = ring;
        self.volumes.nav = nav;
        self.volumes.vol_mgr_hydrated = true;
        self.volumes.last_synced_vol_mgr = Some((call, ring, nav));
        changed
    }

    /// Emit `HwBusCommand::TauSetPromptVolumes` (`0x0243`) when hydrated and changed.
    pub fn take_prompt_volumes_persist_cmd(
        &mut self,
        tau_audio_allowed: bool,
    ) -> Option<HwBusCommand> {
        if !tau_audio_allowed || !self.volumes.vol_mgr_hydrated {
            return None;
        }
        let cur = (self.volumes.call, self.volumes.ringtone, self.volumes.nav);
        if self.volumes.last_synced_vol_mgr == Some(cur) {
            return None;
        }
        self.volumes.last_synced_vol_mgr = Some(cur);
        Some(HwBusCommand::TauSetPromptVolumes {
            bthf_vol: cur.0,
            ringtone_vol: cur.1,
            navi_vol: cur.2,
        })
    }

    /// Arm the post-PreWake / post-Quiesce ACC-ON TAU wake window and reset cached TAU stream state.
    pub fn on_acc_wake(&mut self, now_ms: u64) {
        self.tau_gate.on_acc_wake(now_ms, self.bose_amp);
        self.tau_router.reset_to_media();
        self.pending_eq_tx.clear();
    }

    /// Re-sync `TauAudioStreamRouter` immediately after `TauRouteGate` emits `CMUMEDIA` routing.
    pub fn sync_tau_router_after_route(
        &mut self,
        now_ms: u64,
        force_resync: bool,
    ) -> Vec<HwBusCommand> {
        // A prompt that ended meanwhile is not on `Media` yet: its interrupt has to be cleared.
        let prompt_ended = self.tau_router.matches_stream(AudioStream::Nav)
            && !matches!(
                self.tau_router_stream(),
                AudioStream::Nav | AudioStream::Chime
            );
        if force_resync && !prompt_ended {
            self.tau_router.reset_to_media();
        }
        self.sync_tau_router_and_flush_mute(now_ms)
    }

    /// Choose the entertainment source. A call or voice session in progress holds the change back.
    pub fn set_media_input(&mut self, input: TauMediaInput) {
        self.tau_gate.set_media_input(input);
        self.update_input_hold();
    }

    fn update_input_hold(&mut self) {
        let in_session = matches!(
            self.tau_router_stream(),
            AudioStream::Voice | AudioStream::Call
        );
        self.tau_gate
            .set_input_held(in_session || self.tau_router.holds_input());
    }

    /// Stream the amplifier has to be switched for. Standard cars mix every Guest stream into
    /// `CMUMEDIA`, so there it only matters while something else than the Guest is the media source,
    /// and until a call or voice session that interrupted it is over.
    fn tau_router_stream(&self) -> AudioStream {
        let active = self.active_stream();
        let in_session = matches!(active, AudioStream::Voice | AudioStream::Call);
        if self.bose_amp
            || !self.tau_gate.media_input().is_guest()
            || (in_session && self.tau_router.holds_input())
        {
            active
        } else {
            AudioStream::Media
        }
    }

    pub(super) fn sync_tau_router_and_flush_mute(&mut self, now_ms: u64) -> Vec<HwBusCommand> {
        if self.volumes.stealth_muted || self.tau_gate.changing_input() {
            return Vec::new();
        }
        let (voice, call) = if self.bose_amp {
            (AUDIO_SRC_RINGTONE_PROMPT, AUDIO_SRC_BTHF)
        } else {
            (AUDIO_SRC_CMUMEDIA, AUDIO_SRC_CMUMEDIA)
        };
        let mut tx = self.tau_router.sync(
            self.tau_gate.is_routed() && !self.tau_gate.is_switching_source(),
            TauStreamSources {
                media: self.tau_gate.route_source(),
                voice,
                call,
            },
            self.tau_router_stream(),
            self.focus.volume_hud_hold,
        );
        self.update_input_hold();
        if !tx.is_empty() {
            self.tau_gate.track_prompt_switch(&tx, now_ms);
            self.focus.last_focus_switch_ms = Some(now_ms);
            if self.amp.bose_soft_mute_pending && self.tau_router.matches_stream(AudioStream::Media)
            {
                self.amp.bose_soft_mute_pending = false;
                tx.push(HwBusCommand::TauMute {
                    muted: self.volumes.music_muted,
                    mute_type: MUTE_TYPE_SOFT,
                });
            }
        }
        tx
    }

    /// Ingest a full decoded hardware TAU/Bose `0x019b` (`AmpStatus2`) frame as single source
    /// of truth.
    pub fn on_amp_status2(
        &mut self,
        st: AmpStatus2Snapshot,
        now_ms: u64,
    ) -> Option<AmpStatus2Outcome> {
        if let Some(m) = st.system_mute {
            self.amp.sys_mute = m;
        }
        if let Some(a) = st.bthf_vol_active {
            self.amp.groups.bthf = a;
        }
        if let Some(a) = st.ringtone_vol_active {
            self.amp.groups.ringtone = a;
        }
        if let Some(a) = st.navi_vol_active {
            self.amp.groups.navi = a;
        }
        if !st.has_audio_state() {
            return None;
        }

        let first_rx = *self.amp.first_amp_rx_ms.get_or_insert(now_ms);
        let in_boot_burst = now_ms.saturating_sub(first_rx) < AMP_BOOT_SETTLE_MS
            || self.tau_gate.in_post_acc_settle(now_ms);
        let stream = self.amp.groups.resolve_stream();
        let stream_switched = self.amp.last_external_amp_stream != Some(stream);
        let prev_vol = self.stream_volume(stream);
        let prev_mute = self.volumes.music_muted;

        // Apply `sw_mute` ONLY on Media frames while the bus is on Media (and BEFORE `volume` so
        // `Media vol=0, sw_mute=true` preserves remembered vol). Non-Media (`Nav`/`Voice`/`Call`)
        // `0x019b` frames report active-prompt channel mute (`false`), not entertainment mute
        // (which arrives authoritatively on `0x01aa` `EntertainmentMuteStatus`), and stale
        // in-flight `Media` frames after a prompt bus switch must not clobber a deferred SwcMute.
        if stream == AudioStream::Media
            && (!self.tau_gate.is_routed() || self.tau_router.matches_stream(AudioStream::Media))
        {
            if let Some(m) = st.sw_mute {
                self.volumes.music_muted = m;
                self.amp.bose_soft_mute_pending = false;
            }
        }
        if let Some(v) = st.volume {
            if !(stream != AudioStream::Media
                && v == 0
                && in_boot_burst
                && self.volumes.vol_mgr_hydrated)
            {
                self.set_stream_vol_from_hw(stream, v);
            }
        }
        let cur_vol = self.stream_volume(stream);
        let vol_changed = cur_vol != prev_vol;
        let mute_changed = self.volumes.music_muted != prev_mute;

        if stream != AudioStream::Media {
            self.focus.sticky_stream = Some((stream, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        self.amp.last_external_amp_stream = Some(stream);

        let delta = match (vol_changed, mute_changed) {
            (true, _) => AmpDelta::VolumeChanged,
            (false, true) => AmpDelta::MuteOnly,
            (false, false) => AmpDelta::Unchanged,
        };
        let (display_stream, user_initiated, origin) =
            self.classify_amp_status2_ui(stream, delta, in_boot_burst, stream_switched, now_ms);

        let ui_event = self.volume_ui_event(display_stream, now_ms, user_initiated, origin);
        Some(AmpStatus2Outcome {
            resolved_stream: stream,
            resolved_volume: cur_vol,
            vol_changed,
            mute_changed,
            stream_switched,
            in_boot_burst,
            ui_event,
        })
    }

    fn classify_amp_status2_ui(
        &mut self,
        stream: AudioStream,
        delta: AmpDelta,
        in_boot_burst: bool,
        stream_switched: bool,
        now_ms: u64,
    ) -> (AudioStream, bool, VolumeEventOrigin) {
        let in_focus_switch_grace = self
            .focus
            .last_focus_switch_ms
            .is_some_and(|t0| now_ms.saturating_sub(t0) <= FOCUS_SWITCH_AMP_GRACE_MS);

        if delta == AmpDelta::MuteOnly {
            let ui_pop = !in_boot_burst && !stream_switched && !in_focus_switch_grace;
            if ui_pop {
                self.touch_sticky_latch(now_ms);
                return (AudioStream::Media, true, VolumeEventOrigin::UserMute);
            }
            let latched = self.latched_stream(now_ms);
            let disp = if latched != AudioStream::Media {
                latched
            } else {
                AudioStream::Media
            };
            return (disp, false, VolumeEventOrigin::HardwareSync);
        }

        let vol_changed = delta == AmpDelta::VolumeChanged;
        let ui_pop = !in_boot_burst && !stream_switched && !in_focus_switch_grace && vol_changed;
        if ui_pop && stream == AudioStream::Media {
            self.focus.sticky_stream = None;
        }
        let latched = self.latched_stream(now_ms);
        let disp = if !ui_pop && stream == AudioStream::Media && latched != AudioStream::Media {
            latched
        } else {
            stream
        };
        (disp, ui_pop, VolumeEventOrigin::HardwareSync)
    }

    /// Ingest a hardware Bose TAU `0x01aa` (`EntertainmentMuteStatus`) update and return
    /// `(changed, VolumeUiEvent)`.
    pub fn on_entertainment_mute(&mut self, muted: bool, now_ms: u64) -> (bool, VolumeUiEvent) {
        let prev_muted = self.volumes.music_muted;
        self.volumes.music_muted = muted;
        if !muted && self.volumes.media == 0 && self.volumes.remembered_media > 0 {
            self.volumes.media = self.volumes.remembered_media;
        } else if self.volumes.media > 0 {
            self.volumes.remembered_media = self.volumes.media;
        }
        if !self.tau_gate.is_routed() || self.tau_router.matches_stream(AudioStream::Media) {
            self.amp.bose_soft_mute_pending = false;
        }
        let changed = prev_muted != muted;
        let in_boot_settle = self
            .amp
            .first_amp_rx_ms
            .map_or(now_ms < AMP_BOOT_SETTLE_MS, |t0| {
                now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS
            })
            || self.tau_gate.in_post_acc_settle(now_ms);
        let (user_initiated, origin) = if changed && !in_boot_settle {
            self.touch_sticky_latch(now_ms);
            (true, VolumeEventOrigin::UserMute)
        } else {
            (false, VolumeEventOrigin::HardwareSync)
        };
        (
            changed,
            self.volume_ui_event(AudioStream::Media, now_ms, user_initiated, origin),
        )
    }
}
