// SPDX-License-Identifier: GPL-3.0-or-later
//! External amp per-stream source & interrupt transition state machine.

use super::{MediaInput, AUDIO_SRC_BTHF, AUDIO_SRC_RINGTONE_PROMPT};
use crate::bus::HwBusCommand;
use mzd_protocol::AudioStream;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TauActiveMode {
    #[default]
    Media,
    Nav,
    Voice,
    Call,
}

impl TauActiveMode {
    fn source_id(self, input: MediaInput) -> u8 {
        match self {
            Self::Media | Self::Nav => input.source(),
            Self::Voice => AUDIO_SRC_RINGTONE_PROMPT,
            Self::Call => AUDIO_SRC_BTHF,
        }
    }
}

/// External amp per-stream source & interrupt transition state machine.
#[derive(Debug, Default, Clone)]
pub struct TauAudioStreamRouter {
    current: TauActiveMode,
    pub(super) media_input: MediaInput,
}

impl TauAudioStreamRouter {
    /// Reset cached TAU stream back to `Media` (used on ACC-ON wake and before a
    /// self-healing `CMUMEDIA` re-route so any active `Nav`/`Voice`/`Call` focus re-syncs cleanly).
    pub fn reset_to_media(&mut self) {
        self.current = TauActiveMode::Media;
    }

    /// Returns `true` if the external amp bus is currently switched to `stream`'s channel.
    pub const fn matches_stream(&self, stream: AudioStream) -> bool {
        matches!(
            (self.current, stream),
            (TauActiveMode::Media, AudioStream::Media)
                | (TauActiveMode::Nav, AudioStream::Nav | AudioStream::Chime)
                | (TauActiveMode::Voice, AudioStream::Voice)
                | (TauActiveMode::Call, AudioStream::Call)
        )
    }

    pub fn sync(
        &mut self,
        cmumedia_routed: bool,
        active_stream: AudioStream,
        hud_hold: bool,
    ) -> Vec<HwBusCommand> {
        if !cmumedia_routed {
            return Vec::new();
        }
        let target = match active_stream {
            AudioStream::Call => TauActiveMode::Call,
            AudioStream::Voice => TauActiveMode::Voice,
            AudioStream::Nav | AudioStream::Chime => TauActiveMode::Nav,
            AudioStream::Media => {
                if hud_hold && self.current != TauActiveMode::Media {
                    self.current
                } else {
                    TauActiveMode::Media
                }
            }
        };
        if target == self.current {
            return Vec::new();
        }
        let from = self.current;
        self.current = target;
        let mut out = Vec::with_capacity(2);
        if from == TauActiveMode::Nav {
            out.push(HwBusCommand::TauNaviInterrupt(false));
        }
        if from.source_id(self.media_input) != target.source_id(self.media_input) {
            out.push(HwBusCommand::TauSourceSelect {
                new_src: target.source_id(self.media_input),
                old_src: from.source_id(self.media_input),
            });
        }
        if target == TauActiveMode::Nav {
            out.push(HwBusCommand::TauNaviInterrupt(true));
        }
        out
    }
}
