// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal semantic state sub-structs owned by [`super::AudioController`].

use mzd_protocol::AudioStream;

const FOCUS_BIT_NAV: u8 = 1 << 0;
const FOCUS_BIT_VOICE: u8 = 1 << 1;
const FOCUS_BIT_CALL: u8 = 1 << 2;
const FOCUS_BIT_CHIME: u8 = 1 << 3;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AudioFocusState {
    active_mask: u8,
    pub(super) volume_hud_hold: bool,
    pub(super) sticky_stream: Option<(AudioStream, u64)>,
    pub(super) last_focus_switch_ms: Option<u64>,
}

impl AudioFocusState {
    pub(super) fn set_active(&mut self, stream: AudioStream, active: bool) {
        let bit = match stream {
            AudioStream::Nav => FOCUS_BIT_NAV,
            AudioStream::Voice => FOCUS_BIT_VOICE,
            AudioStream::Call => FOCUS_BIT_CALL,
            AudioStream::Chime => FOCUS_BIT_CHIME,
            AudioStream::Media => return,
        };
        if active {
            self.active_mask |= bit;
        } else {
            self.active_mask &= !bit;
        }
    }

    pub(super) const fn active_stream(&self) -> AudioStream {
        if (self.active_mask & FOCUS_BIT_CALL) != 0 {
            AudioStream::Call
        } else if (self.active_mask & FOCUS_BIT_VOICE) != 0 {
            AudioStream::Voice
        } else if (self.active_mask & FOCUS_BIT_NAV) != 0 {
            AudioStream::Nav
        } else if (self.active_mask & FOCUS_BIT_CHIME) != 0 {
            AudioStream::Chime
        } else {
            AudioStream::Media
        }
    }

    pub(super) const fn needs_mic(&self) -> bool {
        (self.active_mask & (FOCUS_BIT_CALL | FOCUS_BIT_VOICE)) != 0
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct VolumeBank {
    pub(super) media: u8,
    pub(super) remembered_media: u8,
    pub(super) nav: u8,
    pub(super) ringtone: u8,
    pub(super) call: u8,
    pub(super) vol_mgr_hydrated: bool,
    pub(super) last_synced_vol_mgr: Option<(u8, u8, u8)>,
    pub(super) music_muted: bool,
    pub(super) stealth_muted: bool,
}

impl VolumeBank {
    pub(super) const fn new(stealth_muted: bool) -> Self {
        Self {
            media: 24,
            remembered_media: 24,
            nav: 28,
            ringtone: 28,
            call: 30,
            vol_mgr_hydrated: false,
            last_synced_vol_mgr: None,
            music_muted: false,
            stealth_muted,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AmpActiveGroups {
    pub(super) bthf: bool,
    pub(super) ringtone: bool,
    pub(super) navi: bool,
}

impl AmpActiveGroups {
    pub(super) const fn resolve_stream(self) -> AudioStream {
        if self.navi {
            AudioStream::Nav
        } else if self.bthf {
            AudioStream::Call
        } else if self.ringtone {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AmpBusState {
    pub(super) first_amp_rx_ms: Option<u64>,
    pub(super) last_external_amp_stream: Option<AudioStream>,
    pub(super) event_mute: bool,
    pub(super) sys_mute: bool,
    pub(super) bose_soft_mute_pending: bool,
    pub(super) groups: AmpActiveGroups,
}
