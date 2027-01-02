// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit FM/CMU source changes reuse the TAU boot and retry scheduler.
use super::{
    TauRouteEmission, TauRouteGate, TauRoutePhase, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM,
    TAU_ROUTE_CMD_SPACING_MS, TAU_ROUTE_RETRY_OFFSETS_MS,
};
use crate::bus::HwBusCommand;

/// Underlying entertainment input, independent of temporary call/voice/navigation focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MediaInput {
    #[default]
    Cmu,
    Fm,
}

impl MediaInput {
    pub(crate) fn source(self) -> u8 {
        match self {
            Self::Cmu => AUDIO_SRC_CMUMEDIA,
            Self::Fm => AUDIO_SRC_FM,
        }
    }

    pub(super) fn other(self) -> Self {
        match self {
            Self::Cmu => Self::Fm,
            Self::Fm => Self::Cmu,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Selection {
    input: MediaInput,
    sent_ms: u64,
}

/// Tracks the input associated with the TAU scheduler. Until a physical select,
/// a cancelled switch can restore the previous source and confirmation exactly.
#[derive(Debug, Default, Clone, Copy)]
pub(super) enum MediaRoute {
    #[default]
    Boot,
    Switching {
        target: MediaInput,
        previous: Option<Selection>,
        was_confirmed: bool,
    },
    Selected(Selection),
    Prompt {
        resume: MediaInput,
    },
}

impl MediaRoute {
    pub(super) fn explicit_input(self) -> Option<MediaInput> {
        match self {
            Self::Boot => None,
            Self::Switching { target, .. } => Some(target),
            Self::Selected(selection) => Some(selection.input),
            Self::Prompt { resume } => Some(resume),
        }
    }

    pub(super) fn mark_sent(&mut self, now_ms: u64) {
        if let Some(input) = self.explicit_input() {
            *self = Self::Selected(Selection {
                input,
                sent_ms: now_ms,
            });
        }
    }
}

impl TauRouteGate {
    pub(super) fn clear_media_input(&mut self) {
        self.media_route = MediaRoute::Boot;
    }

    pub(crate) fn native_fm_input(&self) -> MediaInput {
        self.media_route.explicit_input().unwrap_or_default()
    }

    pub(super) fn changing_input(&self) -> bool {
        self.media_route.explicit_input().is_some() && self.has_pending_tx()
    }

    pub(crate) fn fm_select_sent_ms(&self) -> Option<u64> {
        match self.media_route {
            MediaRoute::Selected(s) if s.input == MediaInput::Fm => Some(s.sent_ms),
            _ => None,
        }
    }

    pub(crate) fn demote_fm_route(&mut self) {
        if self.native_fm_input() != MediaInput::Fm {
            return;
        }
        self.cancel_media_retry();
        if let TauRoutePhase::TransmittingSequence(st) = &mut self.phase {
            let is_fm_select = |cmd: HwBusCommand| {
                matches!(
                    cmd,
                    HwBusCommand::TauSourceSelect { new_src, .. } if new_src == AUDIO_SRC_FM
                )
            };
            if st.pending_tx.iter().any(|item| is_fm_select(item.cmd)) {
                st.pending_tx.retain(|item| !is_fm_select(item.cmd));
                if let MediaRoute::Switching { was_confirmed, .. } = self.media_route {
                    st.confirmed = was_confirmed;
                    st.source_select_sent = true;
                } else {
                    st.next_retry_idx = TAU_ROUTE_RETRY_OFFSETS_MS.len();
                }
            } else {
                st.next_retry_idx = TAU_ROUTE_RETRY_OFFSETS_MS.len();
            }
        }
        self.media_route = MediaRoute::Boot;
    }

    pub(crate) fn return_prompt_to_cmu(&mut self) {
        if let MediaRoute::Prompt { resume } = &mut self.media_route {
            *resume = MediaInput::Cmu;
        }
    }

    /// The caller orders replies after dispatch. The bus can reply within
    /// the same millisecond, but a pre-dispatch observation cannot confirm.
    pub(crate) fn confirm_source(&mut self, src: u8, now_ms: u64) -> bool {
        let expected = match self.media_route {
            MediaRoute::Boot => MediaInput::Cmu,
            MediaRoute::Selected(s) if now_ms >= s.sent_ms => s.input,
            _ => return false,
        };
        if src == expected.source() {
            return self.phase.mark_confirmed();
        }
        if matches!(self.media_route, MediaRoute::Selected(_)) {
            match &mut self.phase {
                TauRoutePhase::TransmittingSequence(st) => st.confirmed = false,
                TauRoutePhase::Confirmed { routed_at_ms, .. } => {
                    self.phase = Self::await_media_ack(*routed_at_ms, None);
                }
                _ => {}
            }
        }
        false
    }

    fn await_media_ack(now_ms: u64, retry_delay: Option<u64>) -> TauRoutePhase {
        TauRoutePhase::RoutedAwaitingAck {
            routed_at_ms: now_ms,
            first_attempt_started_ms: now_ms,
            next_retry_idx: 0,
            next_retry_at_ms: retry_delay.map(|ms| now_ms.saturating_add(ms)),
            late_bose_reroute_at_ms: None,
        }
    }

    pub(crate) fn cmu_already_selected(&self) -> bool {
        match self.media_route {
            MediaRoute::Boot => true,
            MediaRoute::Switching {
                previous,
                was_confirmed,
                ..
            } => previous.map_or(true, |s| s.input == MediaInput::Cmu && was_confirmed),
            MediaRoute::Selected(s) => {
                s.input == MediaInput::Cmu && self.is_route_confirmed() && !self.has_pending_tx()
            }
            MediaRoute::Prompt { .. } => false,
        }
    }

    fn no_retries_left(&self) -> bool {
        matches!(
            self.phase,
            TauRoutePhase::RoutedAwaitingAck {
                next_retry_at_ms: None,
                ..
            }
        )
    }

    pub(crate) fn retry_unconfirmed_input(&mut self, input: MediaInput, now_ms: u64) {
        if self.media_route.explicit_input() == Some(input) && self.no_retries_left() {
            self.phase = Self::await_media_ack(now_ms, Some(TAU_ROUTE_CMD_SPACING_MS));
        }
    }

    pub(crate) fn fm_confirmation_lost(&self, now_ms: u64) -> bool {
        matches!(self.media_route, MediaRoute::Selected(s) if
            s.input == MediaInput::Fm && now_ms.saturating_sub(s.sent_ms) >= 1_000)
            && self.no_retries_left()
    }

    pub(super) fn track_prompt_switch(&mut self, commands: &[HwBusCommand], now_ms: u64) {
        let Some(input) = self.media_route.explicit_input() else {
            return;
        };
        for command in commands {
            if let HwBusCommand::TauSourceSelect { new_src, .. } = command {
                let returning = *new_src == input.source();
                self.media_route = if returning {
                    MediaRoute::Selected(Selection {
                        input,
                        sent_ms: now_ms,
                    })
                } else {
                    MediaRoute::Prompt { resume: input }
                };
                self.last_route_tx_ms = Some(now_ms);
                self.phase = Self::await_media_ack(
                    now_ms,
                    returning.then_some(TAU_ROUTE_RETRY_OFFSETS_MS[0]),
                );
            }
        }
    }

    fn cancel_media_retry(&mut self) {
        if let TauRoutePhase::RoutedAwaitingAck {
            next_retry_at_ms, ..
        } = &mut self.phase
        {
            *next_retry_at_ms = None;
        }
    }

    fn cancel_pending_select(&mut self) {
        self.cancel_media_retry();
        let TauRoutePhase::TransmittingSequence(st) = &mut self.phase else {
            return;
        };
        if st
            .pending_tx
            .front()
            .is_some_and(|item| matches!(item.cmd, HwBusCommand::TauSourceSelect { .. }))
        {
            st.pending_tx.pop_front();
            if let MediaRoute::Switching {
                previous,
                was_confirmed,
                ..
            } = self.media_route
            {
                self.media_route = previous.map_or(MediaRoute::Boot, MediaRoute::Selected);
                st.confirmed = was_confirmed;
                st.source_select_sent = true; // restored prior completed route
            }
        }
    }

    pub(crate) fn poll_media_route(
        &mut self,
        now_ms: u64,
        audio_allowed: bool,
        can_switch: bool,
        target: MediaInput,
    ) -> Option<TauRouteEmission> {
        if self.media_route.explicit_input().is_some()
            && (!can_switch || target != self.native_fm_input())
        {
            self.cancel_pending_select();
            // Always retain the closing mute release, including during Reverse.
            let step = self.poll_route_detailed(now_ms, audio_allowed);
            self.cancel_media_retry();
            if self.has_pending_tx() || step.is_some() || !can_switch {
                return step;
            }
        }
        if can_switch
            && audio_allowed
            && self.is_routed()
            && !self.has_pending_tx()
            && target != self.native_fm_input()
        {
            if self
                .last_route_tx_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < TAU_ROUTE_CMD_SPACING_MS)
            {
                return None;
            }
            let previous = match self.media_route {
                MediaRoute::Boot => None,
                MediaRoute::Selected(s) => Some(s),
                MediaRoute::Switching { .. } | MediaRoute::Prompt { .. } => return None,
            };
            self.media_route = MediaRoute::Switching {
                target,
                previous,
                was_confirmed: self.is_route_confirmed(),
            };
            self.late_bose_reroute_used = true;
            return Some(self.start_media_switch(now_ms));
        }
        self.poll_route_detailed(now_ms, audio_allowed)
    }
}
