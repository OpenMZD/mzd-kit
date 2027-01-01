// SPDX-License-Identifier: GPL-3.0-or-later
//! External amp per-stream source & interrupt transition state machine.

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
    const fn source_id(self, srcs: TauStreamSources) -> u8 {
        match self {
            Self::Media | Self::Nav => srcs.media,
            Self::Voice => srcs.voice,
            Self::Call => srcs.call,
        }
    }
}

/// Amplifier inputs [`TauAudioStreamRouter`] switches between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TauStreamSources {
    /// The chosen entertainment source, which every other stream hands back to.
    pub media: u8,
    pub voice: u8,
    pub call: u8,
}

/// External amp per-stream source & interrupt transition state machine.
#[derive(Debug, Default, Clone)]
pub struct TauAudioStreamRouter {
    current: TauActiveMode,
}

impl TauAudioStreamRouter {
    /// Reset cached TAU stream back to `Media` (used on ACC-ON wake and before a
    /// self-healing `CMUMEDIA` re-route so any active `Nav`/`Voice`/`Call` focus re-syncs cleanly).
    pub fn reset_to_media(&mut self) {
        self.current = TauActiveMode::Media;
    }

    /// Returns `true` while a voice session or call has taken over the amplifier input.
    pub const fn holds_input(&self) -> bool {
        matches!(self.current, TauActiveMode::Voice | TauActiveMode::Call)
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
        media_routed: bool,
        srcs: TauStreamSources,
        active_stream: AudioStream,
        hud_hold: bool,
    ) -> Vec<HwBusCommand> {
        if !media_routed {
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
        if from.source_id(srcs) != target.source_id(srcs) {
            out.push(HwBusCommand::TauSourceSelect {
                new_src: target.source_id(srcs),
                old_src: from.source_id(srcs),
            });
        }
        if target == TauActiveMode::Nav {
            out.push(HwBusCommand::TauNaviInterrupt(true));
        }
        out
    }
}
