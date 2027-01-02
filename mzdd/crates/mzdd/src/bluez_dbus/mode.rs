// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking single-in-flight `org.bluez.Adapter1` mode state machine.
//!
//! Serializes all `Powered` / `PairableTimeout` / `Pairable` / `DiscoverableTimeout` /
//! `Discoverable` D-Bus `Properties.Set` calls so `mzdd` NEVER abandons an in-flight BlueZ
//! mode update (e.g. blocked behind a 5.12 s BR/EDR `HCI_OP_CREATE_CONN` page in kernel
//! `hci_sync`) or triggers self-inflicted `org.bluez.Error.Busy` storms.

use super::wire::DbusValue;
use super::{
    ADAPTER_MODE_CALL_TIMEOUT_MS, DISABLE_MAX_RETRIES, DISABLE_RETRY_WINDOW_MS,
    DISCOVERABLE_MAX_RETRIES, DISCOVERABLE_RETRY_BACKOFF_MS, DISCOVERABLE_RETRY_WINDOW_MS,
    DISCOVERABLE_STALE_SIGNAL_GRACE,
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModeGoal {
    Idle,
    EnablePairing { timeout_s: u16 },
    DisablePairing { notify_clear: bool },
    ClearPairable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModeStep {
    PoweredOn,
    PairableTimeout(u16),
    Pairable(bool),
    DiscoverableTimeout(u16),
    Discoverable(bool),
}

impl ModeStep {
    pub(super) fn property_name(self) -> &'static str {
        match self {
            Self::PoweredOn => "Powered",
            Self::PairableTimeout(_) => "PairableTimeout",
            Self::Pairable(_) => "Pairable",
            Self::DiscoverableTimeout(_) => "DiscoverableTimeout",
            Self::Discoverable(_) => "Discoverable",
        }
    }

    pub(super) fn property_value(self) -> DbusValue {
        match self {
            Self::PoweredOn => DbusValue::Bool(true),
            Self::PairableTimeout(t) | Self::DiscoverableTimeout(t) => {
                DbusValue::Uint32(u32::from(t))
            }
            Self::Pairable(b) | Self::Discoverable(b) => DbusValue::Bool(b),
        }
    }

    pub(super) fn is_optional_timeout(self) -> bool {
        matches!(
            self,
            Self::PairableTimeout(_) | Self::DiscoverableTimeout(_)
        )
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::PoweredOn => "Powered=true",
            Self::PairableTimeout(_) => "PairableTimeout",
            Self::Pairable(true) => "Pairable=true",
            Self::Pairable(false) => "Pairable=false",
            Self::DiscoverableTimeout(_) => "DiscoverableTimeout",
            Self::Discoverable(true) => "Discoverable=true",
            Self::Discoverable(false) => "Discoverable=false",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct InFlightModeCall {
    pub(super) serial: u32,
    pub(super) goal_gen: u64,
    pub(super) step: ModeStep,
    pub(super) for_goal: ModeGoal,
    pub(super) deadline: Instant,
}

pub(super) struct AdapterModeState {
    pub(super) goal: ModeGoal,
    pub(super) goal_gen: u64,
    pub(super) pairing_active_intent: bool,
    pub(super) next_step: Option<ModeStep>,
    pub(super) in_flight: Option<InFlightModeCall>,
    started_at: Option<Instant>,
    retry_at: Option<Instant>,
    pub(super) retries_used: u8,
    grace_until: Option<Instant>,
    pub(super) pending_clear_pairable: bool,
}

impl AdapterModeState {
    pub(super) fn new() -> Self {
        Self {
            goal: ModeGoal::Idle,
            goal_gen: 0,
            pairing_active_intent: false,
            next_step: None,
            in_flight: None,
            started_at: None,
            retry_at: None,
            retries_used: 0,
            grace_until: None,
            pending_clear_pairable: false,
        }
    }

    fn bump_goal_gen(&mut self) {
        self.goal_gen = self.goal_gen.wrapping_add(1);
    }

    fn clear_goal_progress(&mut self) {
        self.goal = ModeGoal::Idle;
        self.next_step = None;
        self.retry_at = None;
        self.retries_used = 0;
        self.started_at = None;
    }

    pub(super) fn has_active_work(&self) -> bool {
        self.in_flight.is_some() || (self.goal != ModeGoal::Idle && self.retry_at.is_none())
    }

    pub(super) fn matches_in_flight(&self, serial: u32) -> bool {
        self.in_flight.as_ref().is_some_and(|c| c.serial == serial)
    }

    pub(super) fn protect_pairing(&self, now: Instant) -> bool {
        matches!(self.goal, ModeGoal::EnablePairing { .. })
            || (self.pairing_active_intent && self.grace_until.is_some_and(|until| now < until))
    }

    pub(super) fn is_disabling_or_clearing(&self) -> bool {
        self.pending_clear_pairable
            || matches!(
                self.goal,
                ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable
            )
    }

    pub(super) fn set_initial_pairing_intent(&mut self, discoverable: bool, now: Instant) {
        self.pairing_active_intent = discoverable;
        if discoverable {
            self.grace_until = Some(now + DISCOVERABLE_STALE_SIGNAL_GRACE);
            self.pending_clear_pairable = false;
        } else {
            self.grace_until = None;
        }
    }

    pub(super) fn request_enable_pairing(&mut self, timeout_s: u16, now: Instant) {
        let new_goal = ModeGoal::EnablePairing { timeout_s };
        self.pairing_active_intent = true;
        self.grace_until = Some(now + DISCOVERABLE_STALE_SIGNAL_GRACE);
        self.pending_clear_pairable = false;
        // If an identical EnablePairing step is already in flight for the current generation, keep
        // waiting on it rather than resetting deadlines or issuing a duplicate Set while
        // bluetoothd holds pending_settings.
        if self.goal == new_goal
            && self
                .in_flight
                .as_ref()
                .is_some_and(|c| c.goal_gen == self.goal_gen)
        {
            return;
        }
        self.bump_goal_gen();
        self.goal = new_goal;
        self.next_step = Some(ModeStep::PoweredOn);
        self.started_at = Some(now);
        self.retry_at = None;
        self.retries_used = 0;
    }

    pub(super) fn request_disable_pairing(&mut self, notify_clear: bool) {
        let new_goal = ModeGoal::DisablePairing { notify_clear };
        self.pairing_active_intent = false;
        self.grace_until = None;
        self.pending_clear_pairable = false;
        if let ModeGoal::DisablePairing {
            notify_clear: prev_notify,
        } = self.goal
        {
            if self.in_flight.is_some() {
                let merged = ModeGoal::DisablePairing {
                    notify_clear: prev_notify || notify_clear,
                };
                self.goal = merged;
                if let Some(ref mut inflight) = self.in_flight {
                    if inflight.goal_gen == self.goal_gen {
                        inflight.for_goal = merged;
                    }
                }
                return;
            }
        }
        self.bump_goal_gen();
        self.goal = new_goal;
        self.next_step = Some(ModeStep::Pairable(false));
        // Defer started_at until ready_step() actually dispatches so waiting behind a slow
        // superseded EnablePairing call never starves DisablePairing's 5.5 s retry budget.
        self.started_at = None;
        self.retry_at = None;
        self.retries_used = 0;
    }

    pub(super) fn request_clear_pairable(&mut self) {
        self.pending_clear_pairable = false;
        self.bump_goal_gen();
        self.goal = ModeGoal::ClearPairable;
        self.next_step = Some(ModeStep::Pairable(false));
        // Defer started_at until ready_step() actually dispatches.
        self.started_at = None;
        self.retry_at = None;
        self.retries_used = 0;
    }

    pub(super) fn next_step_after(goal: ModeGoal, done: ModeStep) -> Option<ModeStep> {
        match (goal, done) {
            (ModeGoal::EnablePairing { timeout_s }, ModeStep::PoweredOn) => {
                Some(ModeStep::PairableTimeout(timeout_s))
            }
            (ModeGoal::EnablePairing { .. }, ModeStep::PairableTimeout(_)) => {
                Some(ModeStep::Pairable(true))
            }
            (ModeGoal::EnablePairing { timeout_s }, ModeStep::Pairable(true)) => {
                Some(ModeStep::DiscoverableTimeout(timeout_s))
            }
            (ModeGoal::EnablePairing { .. }, ModeStep::DiscoverableTimeout(_)) => {
                Some(ModeStep::Discoverable(true))
            }
            (ModeGoal::DisablePairing { .. }, ModeStep::Pairable(false)) => {
                Some(ModeStep::Discoverable(false))
            }
            _ => None,
        }
    }

    pub(super) fn ready_step(&mut self, now: Instant) -> Option<(ModeGoal, ModeStep, bool)> {
        if self.in_flight.is_some() || self.goal == ModeGoal::Idle {
            return None;
        }
        let is_retry = if let Some(due) = self.retry_at {
            if now < due {
                return None;
            }
            self.retry_at = None;
            self.retries_used = self.retries_used.saturating_add(1);
            true
        } else {
            false
        };
        let step = self.next_step.take()?;
        self.started_at.get_or_insert(now);
        Some((self.goal, step, is_retry))
    }

    pub(super) fn set_in_flight(
        &mut self,
        serial: u32,
        step: ModeStep,
        goal: ModeGoal,
        now: Instant,
    ) {
        self.in_flight = Some(InFlightModeCall {
            serial,
            goal_gen: self.goal_gen,
            step,
            for_goal: goal,
            deadline: now + Duration::from_millis(ADAPTER_MODE_CALL_TIMEOUT_MS),
        });
    }

    pub(super) fn take_in_flight_if_serial(&mut self, serial: u32) -> Option<InFlightModeCall> {
        self.matches_in_flight(serial)
            .then(|| self.in_flight.take())
            .flatten()
    }

    pub(super) fn take_timed_out_in_flight(&mut self, now: Instant) -> Option<InFlightModeCall> {
        self.in_flight
            .as_ref()
            .is_some_and(|c| now >= c.deadline)
            .then(|| self.in_flight.take())
            .flatten()
    }

    pub(super) fn finish_goal(&mut self, now: Instant) {
        match self.goal {
            ModeGoal::EnablePairing { .. } => {
                self.grace_until = Some(now + DISCOVERABLE_STALE_SIGNAL_GRACE);
            }
            ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable => {
                self.pending_clear_pairable = false;
            }
            ModeGoal::Idle => {}
        }
        self.clear_goal_progress();
    }

    pub(super) fn exhaust_current_goal(&mut self) {
        if matches!(
            self.goal,
            ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable
        ) {
            self.pending_clear_pairable = false;
        }
        self.clear_goal_progress();
    }

    /// Schedule a bounded retry for `failed_step`. Returns `true` if a retry was queued or
    /// `false` if the retry budget/window is exhausted.
    pub(super) fn schedule_retry_or_exhaust(
        &mut self,
        failed_step: ModeStep,
        now: Instant,
    ) -> bool {
        let (max_retries, window_ms) = match self.goal {
            ModeGoal::EnablePairing { .. } => {
                (DISCOVERABLE_MAX_RETRIES, DISCOVERABLE_RETRY_WINDOW_MS)
            }
            ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable => {
                (DISABLE_MAX_RETRIES, DISABLE_RETRY_WINDOW_MS)
            }
            ModeGoal::Idle => return false,
        };
        let elapsed_ms = self
            .started_at
            .map_or(0, |t0| now.saturating_duration_since(t0).as_millis() as u64);
        if self.retries_used < max_retries && elapsed_ms < window_ms {
            self.next_step = Some(failed_step);
            self.retry_at = Some(now + Duration::from_millis(DISCOVERABLE_RETRY_BACKOFF_MS));
            true
        } else {
            self.exhaust_current_goal();
            false
        }
    }

    pub(super) fn abort_pairing_state(&mut self) {
        self.bump_goal_gen();
        self.pairing_active_intent = false;
        self.grace_until = None;
        self.pending_clear_pairable = false;
        self.clear_goal_progress();
    }

    pub(super) fn on_external_discoverable_off(&mut self, pairable_still_on: bool) {
        self.pairing_active_intent = false;
        self.grace_until = None;
        if pairable_still_on {
            self.pending_clear_pairable = true;
        }
    }

    pub(super) fn on_external_discoverable_on(
        &mut self,
        adapter_ready_for_pairing: bool,
        now: Instant,
    ) -> bool {
        if matches!(self.goal, ModeGoal::EnablePairing { .. })
            && self.in_flight.is_none()
            && adapter_ready_for_pairing
        {
            self.finish_goal(now);
            true
        } else {
            false
        }
    }

    pub(super) fn take_pending_clear_pairable(&mut self) -> bool {
        if self.pending_clear_pairable && self.goal == ModeGoal::Idle && self.in_flight.is_none() {
            self.pending_clear_pairable = false;
            true
        } else {
            false
        }
    }

    pub(super) fn reset_transport_state(&mut self) {
        self.bump_goal_gen();
        self.in_flight = None;
        self.grace_until = None;
        self.pending_clear_pairable = false;
        self.clear_goal_progress();
    }
}
