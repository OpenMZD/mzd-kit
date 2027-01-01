// SPDX-License-Identifier: GPL-3.0-or-later
//! Deadline calculation, 60 ms-spaced TX sequence scheduling, and closed-loop retry transitions
//! for [`TauRouteGate`].

use super::tau_gate::TauRouteGate;
use super::tau_types::{
    ActiveRouteMeta, ScheduledTauTx, TauRouteEmission, TauRoutePhase, TauRouteReason,
    TransmittingRouteState,
};
use super::{
    TauMediaInput, AMP_BOOT_SETTLE_MS, AUDIO_SRC_NONE, LAST_MODE_SRC_CARPLAY, MUTE_TYPE_EVENT,
    MUTE_TYPE_SOFT, TAU_BOSE_TRANSIENT_SUPPRESS_MS, TAU_LAST_MODE_WAIT_TIMEOUT_MS,
    TAU_ROUTE_CMD_SPACING_MS, TAU_ROUTE_RETRY_OFFSETS_MS, TAU_TUNE_AFTER_SELECT_MS,
};
use crate::bus::HwBusCommand;
use std::collections::VecDeque;

struct SequenceLaunch {
    reason: TauRouteReason,
    attempt: u8,
    include_last_mode: bool,
    include_status_query: bool,
    source_select_sent: bool,
    first_attempt_started_ms: u64,
    next_retry_idx: usize,
    prior_routed_at_ms: Option<u64>,
    late_bose_reroute_at_ms: Option<u64>,
}

impl TauRouteGate {
    /// Next monotonic deadline (ms) at which [`Self::poll_route_detailed`] or
    /// [`Self::poll_bose_transient_expiry`] will have work to execute, or `None` when idle.
    pub fn next_deadline_ms(&self, audio_allowed: bool) -> Option<u64> {
        if !audio_allowed {
            return None;
        }
        let mut earliest: Option<u64> = None;
        let mut consider = |dl: u64| {
            earliest = Some(earliest.map_or(dl, |cur| cur.min(dl)));
        };

        if self.change_due && !self.input_held && self.is_routed() && !self.has_pending_tx() {
            consider(0);
        }
        match &self.phase {
            TauRoutePhase::TransmittingSequence(st) => {
                if let Some(front) = st.pending_tx.front() {
                    consider(front.due_ms);
                }
            }
            TauRoutePhase::AwaitingReady => {
                if let Some(wait_t0) = self.wait_started_ms {
                    let need_lm_or_tau_wait = self.cached_last_mode.is_none()
                        || (self.acc_wake.is_none()
                            && self.last_tau_status.is_some_and(|s| s.is_not_ready()));
                    let lm_ready_at = if need_lm_or_tau_wait {
                        wait_t0.saturating_add(TAU_LAST_MODE_WAIT_TIMEOUT_MS)
                    } else {
                        0
                    };
                    if let Some(w) = self.acc_wake {
                        if let Some(probe) = w.probe_at_ms() {
                            consider(probe);
                        }
                        consider(w.route_ready_at_ms().max(lm_ready_at));
                    } else if need_lm_or_tau_wait {
                        consider(lm_ready_at);
                    }
                }
            }
            TauRoutePhase::RoutedAwaitingAck {
                next_retry_at_ms,
                late_bose_reroute_at_ms,
                ..
            } => {
                if let Some(reroute_at) = late_bose_reroute_at_ms {
                    consider(*reroute_at);
                }
                if let Some(retry_at) = next_retry_at_ms.filter(|_| !self.retries_held()) {
                    consider(retry_at);
                }
            }
            TauRoutePhase::Confirmed {
                late_bose_reroute_at_ms,
                ..
            } => {
                if let Some(reroute_at) = late_bose_reroute_at_ms {
                    consider(*reroute_at);
                }
            }
        }

        if let Some(w) = self.acc_wake {
            if w.pending_bose_false_drop {
                consider(w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS));
            }
        }

        earliest
    }

    /// True while post-ACC wake, active spaced TX, post-TX settle, or unconfirmed post-ACC retries
    /// should suppress unsolicited Volume HUD popups from booting/sync `0x019b` echoes.
    pub fn in_post_acc_settle(&self, now_ms: u64) -> bool {
        let in_pre_route_acc_wake = !self.is_routed()
            && self.acc_wake.is_some_and(|w| {
                now_ms
                    < w.route_ready_at_ms()
                        .max(w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS))
            });
        let in_active_sequence = matches!(self.phase, TauRoutePhase::TransmittingSequence(_));
        let in_post_tx_settle = self
            .last_route_tx_ms
            .or_else(|| self.routed_at_ms())
            .is_some_and(|t0| now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS);
        let in_unconfirmed_acc_retry = self.acc_wake.is_some()
            && !self.retries_held()
            && matches!(
                self.phase,
                TauRoutePhase::RoutedAwaitingAck {
                    next_retry_at_ms: Some(_),
                    ..
                }
            );
        in_pre_route_acc_wake || in_active_sequence || in_post_tx_settle || in_unconfirmed_acc_retry
    }

    pub(super) fn start_media_switch(&mut self, now_ms: u64) -> TauRouteEmission {
        self.start_spaced_sequence(
            now_ms,
            SequenceLaunch {
                reason: TauRouteReason::MediaChange,
                attempt: 1,
                include_last_mode: false,
                include_status_query: false,
                source_select_sent: false,
                first_attempt_started_ms: now_ms,
                next_retry_idx: 0,
                prior_routed_at_ms: self.routed_at_ms(),
                late_bose_reroute_at_ms: None,
            },
        )
    }

    pub fn poll_route(&mut self, now_ms: u64, audio_allowed: bool) -> Vec<HwBusCommand> {
        self.poll_route_detailed(now_ms, audio_allowed)
            .map(|em| em.cmds)
            .unwrap_or_default()
    }

    pub fn poll_route_detailed(
        &mut self,
        now_ms: u64,
        audio_allowed: bool,
    ) -> Option<TauRouteEmission> {
        if !audio_allowed {
            return None;
        }
        let launch = match &self.phase {
            TauRoutePhase::TransmittingSequence(_) => {
                return self.drain_due_steps(now_ms, false);
            }
            TauRoutePhase::Confirmed { routed_at_ms, .. }
            | TauRoutePhase::RoutedAwaitingAck { routed_at_ms, .. }
                if self.change_due && !self.input_held =>
            {
                SequenceLaunch {
                    reason: TauRouteReason::SourceChange,
                    attempt: 1,
                    include_last_mode: false,
                    include_status_query: false,
                    source_select_sent: false,
                    first_attempt_started_ms: now_ms,
                    next_retry_idx: 0,
                    prior_routed_at_ms: Some(*routed_at_ms),
                    late_bose_reroute_at_ms: None,
                }
            }
            TauRoutePhase::Confirmed {
                routed_at_ms,
                late_bose_reroute_at_ms: Some(at),
            } if now_ms >= *at => Self::late_bose_launch(now_ms, *routed_at_ms),
            TauRoutePhase::Confirmed { .. } => return None,
            TauRoutePhase::RoutedAwaitingAck {
                routed_at_ms,
                first_attempt_started_ms,
                next_retry_idx,
                next_retry_at_ms,
                late_bose_reroute_at_ms,
            } => {
                if late_bose_reroute_at_ms.is_some_and(|at| now_ms >= at) {
                    Self::late_bose_launch(now_ms, *routed_at_ms)
                } else if !self.retries_held()
                    && next_retry_at_ms.is_some_and(|retry_at| now_ms >= retry_at)
                {
                    let new_retry_idx = *next_retry_idx + 1;
                    let attempt = (new_retry_idx + 1) as u8;
                    SequenceLaunch {
                        reason: TauRouteReason::ClosedLoopRetry { attempt },
                        attempt,
                        include_last_mode: false,
                        include_status_query: !self.is_tau_connected()
                            && !(attempt == 2
                                && self.acc_wake.is_some_and(|w| w.tau.status_rechecked())),
                        source_select_sent: true,
                        first_attempt_started_ms: *first_attempt_started_ms,
                        next_retry_idx: new_retry_idx,
                        prior_routed_at_ms: Some(*routed_at_ms),
                        late_bose_reroute_at_ms: *late_bose_reroute_at_ms,
                    }
                } else {
                    return None;
                }
            }
            TauRoutePhase::AwaitingReady => {
                let reason = self.ready_initial_reason(now_ms)?;
                SequenceLaunch {
                    reason,
                    attempt: 1,
                    include_last_mode: true,
                    include_status_query: false,
                    source_select_sent: false,
                    first_attempt_started_ms: now_ms,
                    next_retry_idx: 0,
                    prior_routed_at_ms: None,
                    late_bose_reroute_at_ms: None,
                }
            }
        };
        Some(self.start_spaced_sequence(now_ms, launch))
    }

    const fn late_bose_launch(now_ms: u64, prior_routed_at_ms: u64) -> SequenceLaunch {
        SequenceLaunch {
            reason: TauRouteReason::LateBoseReroute,
            attempt: 1,
            include_last_mode: true,
            include_status_query: false,
            source_select_sent: false,
            first_attempt_started_ms: now_ms,
            next_retry_idx: 0,
            prior_routed_at_ms: Some(prior_routed_at_ms),
            late_bose_reroute_at_ms: None,
        }
    }

    fn ready_initial_reason(&self, now_ms: u64) -> Option<TauRouteReason> {
        let wait_t0 = self.wait_started_ms?;
        let timed_out = now_ms.saturating_sub(wait_t0) >= TAU_LAST_MODE_WAIT_TIMEOUT_MS;
        if self.cached_last_mode.is_none() && !timed_out {
            return None;
        }
        if let Some(w) = self.acc_wake {
            if now_ms < w.route_ready_at_ms() {
                return None;
            }
            return Some(TauRouteReason::PrewakeAccWake {
                bose_confirmed: w.bose_ready_at_ms.is_some(),
            });
        }
        if self.last_tau_status.is_some_and(|s| s.is_not_ready()) && !timed_out {
            return None;
        }
        Some(TauRouteReason::ColdBoot)
    }

    fn resolve_route_params(&self) -> (u8, bool, Option<(u8, u8, u8)>) {
        let off_src = |playing: u8| {
            if playing == self.media.source_index() {
                AUDIO_SRC_NONE
            } else {
                playing
            }
        };
        if let Some(from) = self.changed_from {
            // Only the source changes: the user's mute and the stored LastMode stay as they are.
            return (off_src(from), false, None);
        }
        match self.cached_last_mode {
            Some(lm) => {
                let off = off_src(lm.current_src);
                let set_lm = if lm.active_src == LAST_MODE_SRC_CARPLAY {
                    None
                } else {
                    Some((LAST_MODE_SRC_CARPLAY, lm.active_src, lm.broadcast_src))
                };
                (off, lm.ent_muted, set_lm)
            }
            None => (AUDIO_SRC_NONE, false, None),
        }
    }

    fn start_spaced_sequence(&mut self, now_ms: u64, launch: SequenceLaunch) -> TauRouteEmission {
        // Every sequence sends the latest choice; a retry repeats the route it belongs to.
        self.change_due = false;
        if !matches!(
            launch.reason,
            TauRouteReason::SourceChange | TauRouteReason::ClosedLoopRetry { .. }
        ) {
            self.changed_from = None;
        }
        let new_src = self.route_source();
        let (off_src, ent_muted, set_last_mode) = match self.media_route.explicit_input() {
            Some(input) => (input.other().source(), false, None),
            None => self.resolve_route_params(),
        };
        let mut pending_tx = VecDeque::with_capacity(6);
        if launch.include_status_query {
            pending_tx.push_back(ScheduledTauTx {
                due_ms: now_ms,
                cmd: HwBusCommand::TauQueryStatus,
            });
        }
        pending_tx.push_back(ScheduledTauTx {
            due_ms: now_ms,
            cmd: HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_EVENT,
            },
        });
        let t_src = now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
        pending_tx.push_back(ScheduledTauTx {
            due_ms: t_src,
            cmd: HwBusCommand::TauSourceSelect {
                new_src,
                old_src: off_src,
            },
        });
        // Tuner only (`t + 260 ms`): tune the station (`0x01A1`) before anything is heard.
        let mut t_selected = t_src;
        if let TauMediaInput::Tuner {
            band,
            freq_khz: Some(freq_khz),
            hd_channel,
        } = self.media
        {
            t_selected = t_src.saturating_add(TAU_TUNE_AFTER_SELECT_MS);
            pending_tx.push_back(ScheduledTauTx {
                due_ms: t_selected,
                cmd: HwBusCommand::RadioDirectTune {
                    band,
                    freq_khz,
                    hd_channel,
                },
            });
        }
        // Step 2 (`t + 120 ms`, tuner `t + 320 ms`): EventMute OFF (`0x0187 [A0,24,01,02]`)
        let t_unmute = t_selected.saturating_add(TAU_ROUTE_CMD_SPACING_MS);

        pending_tx.push_back(ScheduledTauTx {
            due_ms: t_unmute,
            cmd: HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_EVENT,
            },
        });
        let mut final_ms = t_unmute;
        if ent_muted {
            final_ms = t_unmute.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
            pending_tx.push_back(ScheduledTauTx {
                due_ms: final_ms,
                cmd: HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
            });
        }
        if launch.include_last_mode {
            if let Some((active, prev, broadcast)) = set_last_mode {
                pending_tx.push_back(ScheduledTauTx {
                    due_ms: final_ms,
                    cmd: HwBusCommand::TauSetLastMode {
                        active,
                        prev,
                        broadcast,
                    },
                });
            }
        }
        let meta = ActiveRouteMeta {
            reason: launch.reason,
            attempt: launch.attempt,
            off_src,
            soft_unmute: ent_muted,
        };
        self.phase = TauRoutePhase::TransmittingSequence(TransmittingRouteState {
            meta,
            pending_tx,
            source_select_sent: launch.source_select_sent,
            confirmed: false,
            first_attempt_started_ms: launch.first_attempt_started_ms,
            next_retry_idx: launch.next_retry_idx,
            prior_routed_at_ms: launch.prior_routed_at_ms,
            late_bose_reroute_at_ms: launch.late_bose_reroute_at_ms,
        });
        self.drain_due_steps(now_ms, true)
            .expect("t+0 step is immediately due")
    }

    fn drain_due_steps(&mut self, now_ms: u64, seq_started: bool) -> Option<TauRouteEmission> {
        let TauRoutePhase::TransmittingSequence(ref mut st) = self.phase else {
            return None;
        };
        let mut cmds = Vec::new();
        while let Some(&front) = st.pending_tx.front() {
            if front.due_ms > now_ms {
                break;
            }
            let item = st.pending_tx.pop_front().unwrap();
            let selecting = matches!(item.cmd, HwBusCommand::TauSourceSelect { .. });
            if selecting {
                st.source_select_sent = true;
                self.media_route.mark_sent(now_ms);
            }
            cmds.push(item.cmd);
            // Keep the mute bracket spaced even after a delayed reactor tick.
            if selecting && self.media_route.explicit_input().is_some() {
                if let Some(next) = st.pending_tx.front_mut() {
                    next.due_ms = now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
                }
                break;
            }
        }
        if cmds.is_empty() {
            return None;
        }
        self.last_route_tx_ms = Some(now_ms);
        let meta = st.meta;
        let seq_completed = st.pending_tx.is_empty();
        if seq_completed {
            self.phase = if st.confirmed {
                TauRoutePhase::Confirmed {
                    routed_at_ms: now_ms,
                    late_bose_reroute_at_ms: st.late_bose_reroute_at_ms,
                }
            } else {
                let next_retry_at_ms =
                    TAU_ROUTE_RETRY_OFFSETS_MS
                        .get(st.next_retry_idx)
                        .map(|&offset| {
                            st.first_attempt_started_ms
                                .saturating_add(offset)
                                .max(now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS))
                        });
                TauRoutePhase::RoutedAwaitingAck {
                    routed_at_ms: now_ms,
                    first_attempt_started_ms: st.first_attempt_started_ms,
                    next_retry_idx: st.next_retry_idx,
                    next_retry_at_ms,
                    late_bose_reroute_at_ms: st.late_bose_reroute_at_ms,
                }
            };
        }
        Some(TauRouteEmission {
            cmds,
            reason: meta.reason,
            attempt: meta.attempt,
            seq_started,
            seq_completed,
            off_src: meta.off_src,
            soft_unmute: meta.soft_unmute,
        })
    }
}
