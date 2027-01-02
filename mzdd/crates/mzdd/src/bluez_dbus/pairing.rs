// SPDX-License-Identifier: GPL-3.0-or-later
//! Adapter pairing, non-blocking single-in-flight mode transitions, and event polling
//! for [`BluezDbusClient`].

use super::client::{BluezDbusClient, BluezDbusEvent, BluezState};
use super::mode::{AdapterModeState, ModeGoal, ModeStep};
use super::wire::DbusValue;
use super::{
    DbusError, BLUEZ_IFACE_ADAPTER, BLUEZ_IFACE_DEVICE, DISABLE_MAX_RETRIES,
    DISCOVERABLE_MAX_RETRIES,
};
use std::time::Instant;

const MAX_PUMP_ITERS: usize = 16;

impl BluezState {
    fn apply_step_success_to_cache(&mut self, step: ModeStep) {
        if let Some(ref mut a) = self.adapter {
            match step {
                ModeStep::PoweredOn => a.powered = true,
                ModeStep::Pairable(b) => a.pairable = b,
                ModeStep::Discoverable(b) => a.discoverable = b,
                ModeStep::PairableTimeout(_) | ModeStep::DiscoverableTimeout(_) => {}
            }
        }
    }

    fn complete_mode_goal(&mut self, goal: ModeGoal, now: Instant) {
        self.mode.finish_goal(now);
        match goal {
            ModeGoal::EnablePairing { .. } => {
                if let Some(ref mut a) = self.adapter {
                    a.powered = true;
                    a.pairable = true;
                    a.discoverable = true;
                }
                // Always emit confirmed `(true, true)` after all steps succeed so `mzdd-core`
                // starts (or refreshes) the 120 s countdown strictly upon BlueZ confirmation.
                self.last_emitted_adapter_state = Some((true, true));
                self.pending_events
                    .push_back(BluezDbusEvent::AdapterStateChanged {
                        discoverable: true,
                        pairable: true,
                    });
            }
            ModeGoal::DisablePairing { notify_clear } => {
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                    a.discoverable = false;
                }
                self.emit_adapter_state_if_changed(now);
                // Only emit PairingCleared when the adapter is actually powered; BlueZ 5.66
                // property_set_mode() treats Pairable=false / Discoverable=false as instant
                // no-ops while Powered == false, which must not clear a powered-off fault.
                let adapter_powered = self.adapter.as_ref().is_some_and(|a| a.powered);
                if notify_clear && adapter_powered {
                    self.pending_events
                        .push_back(BluezDbusEvent::PairingCleared);
                }
            }
            ModeGoal::ClearPairable => {
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                }
                self.emit_adapter_state_if_changed(now);
            }
            ModeGoal::Idle => {}
        }
    }

    pub(super) fn handle_mode_step_failure(
        &mut self,
        goal: ModeGoal,
        step: ModeStep,
        err: DbusError,
        now: Instant,
    ) {
        eprintln!("mzdd: bluez {} failed: {err}", step.label());
        // Never retry a 7.0 s hung-call Timeout (retrying risks stacking on a wedged bluetoothd),
        // and never spin-retry non-transient errors on disable/pairable cleanup.
        let can_retry = match goal {
            ModeGoal::EnablePairing { .. } => !matches!(err, DbusError::Timeout),
            ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable => err.is_transient_busy(),
            ModeGoal::Idle => false,
        };
        let retrying = if can_retry {
            self.mode.schedule_retry_or_exhaust(step, now)
        } else {
            self.mode.exhaust_current_goal();
            false
        };
        if retrying {
            return;
        }
        match goal {
            ModeGoal::EnablePairing { .. } => {
                let pairable_left_on = self.adapter.as_ref().is_some_and(|a| a.pairable);
                let may_commit_discoverable_late =
                    step == ModeStep::Discoverable(true) && matches!(err, DbusError::Timeout);
                let may_commit_pairable_late =
                    step == ModeStep::Pairable(true) && matches!(err, DbusError::Timeout);
                self.mode.abort_pairing_state();
                if let Some(ref mut a) = self.adapter {
                    a.discoverable = false;
                }
                self.last_emitted_adapter_state = Some((false, false));
                self.pending_events
                    .push_back(BluezDbusEvent::DiscoverableFailed(err.to_string()));
                if may_commit_discoverable_late {
                    // A timed-out Discoverable=true might still commit late in bluetoothd;
                    // queue Pairable=false + Discoverable=false with notify_clear=false so
                    // the genuine DiscoverableFailed fault stays intact.
                    self.mode.request_disable_pairing(false);
                } else if pairable_left_on || may_commit_pairable_late {
                    // Clean up Pairable=false asynchronously without emitting PairingCleared
                    // (so the genuine DiscoverableFailed fault stays intact).
                    self.mode.request_clear_pairable();
                }
            }
            ModeGoal::DisablePairing { .. } => {
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                    a.discoverable = false;
                }
                self.emit_adapter_state_if_changed(now);
            }
            ModeGoal::ClearPairable => {
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                }
                self.emit_adapter_state_if_changed(now);
            }
            ModeGoal::Idle => {}
        }
    }

    pub(super) fn on_mode_call_reply(
        &mut self,
        serial: u32,
        res: Result<(), DbusError>,
        now: Instant,
    ) -> Result<(), DbusError> {
        let Some(call) = self.mode.take_in_flight_if_serial(serial) else {
            return Ok(());
        };
        if res.is_ok() {
            self.apply_step_success_to_cache(call.step);
        }
        // If desired goal generation changed while this call was in flight (e.g. CancelPairing
        // or CancelPairing + StartPairing ABA arrived during a slow Discoverable=true), discard
        // the superseded result cleanly; the next pump iteration will dispatch the active goal.
        if call.goal_gen != self.mode.goal_gen {
            if let Err(ref e) = res {
                if e.is_transport_fatal() {
                    return Err(e.clone());
                }
                eprintln!(
                    "mzdd: bluez superseded {} finished with error (ignored): {e}",
                    call.step.label()
                );
            }
            return Ok(());
        }
        match res {
            Ok(()) => {
                if let Some(next) = AdapterModeState::next_step_after(call.for_goal, call.step) {
                    self.mode.next_step = Some(next);
                } else {
                    self.complete_mode_goal(call.for_goal, now);
                }
            }
            Err(e) if e.is_transport_fatal() => return Err(e),
            Err(e) if call.step.is_optional_timeout() => {
                eprintln!("mzdd: bluez {} warn: {e}", call.step.label());
                if let Some(next) = AdapterModeState::next_step_after(call.for_goal, call.step) {
                    self.mode.next_step = Some(next);
                } else {
                    self.complete_mode_goal(call.for_goal, now);
                }
            }
            Err(e)
                if matches!(call.for_goal, ModeGoal::DisablePairing { .. })
                    && call.step == ModeStep::Pairable(false)
                    && !e.is_transient_busy() =>
            {
                eprintln!("mzdd: bluez disable Pairable warn: {e}");
                self.mode.next_step = Some(ModeStep::Discoverable(false));
            }
            Err(e) => {
                self.handle_mode_step_failure(call.for_goal, call.step, e, now);
            }
        }
        Ok(())
    }

    pub(super) fn check_mode_timeout(&mut self, now: Instant) {
        if let Some(timed_out) = self.mode.take_timed_out_in_flight(now) {
            if timed_out.goal_gen == self.mode.goal_gen {
                self.handle_mode_step_failure(
                    timed_out.for_goal,
                    timed_out.step,
                    DbusError::Timeout,
                    now,
                );
            } else {
                eprintln!(
                    "mzdd: bluez superseded {} timed out after in-flight wait",
                    timed_out.step.label()
                );
            }
        }
    }
}

impl BluezDbusClient {
    /// Returns `true` when an `Adapter1` mode `Set` call is in flight or immediately ready to
    /// dispatch (allows the worker loop to poll snappily while a mode sequence progresses).
    pub(crate) fn has_active_mode_op(&self) -> bool {
        self.state.mode.has_active_work()
    }

    /// Record a pairing window requested before `bootstrap_bluez()` completes so bootstrap does
    /// not emit a transient `(false, false)` adapter state flicker right before enabling pairing,
    /// and pre-bootstrap stale `Adapter1` `PropertiesChanged(Discoverable=false)` signals cannot
    /// clear pairing intent or trip `pending_clear_pairable`.
    pub(crate) fn set_initial_pairing_intent(&mut self, discoverable: bool) {
        self.state
            .mode
            .set_initial_pairing_intent(discoverable, Instant::now());
    }

    pub(crate) fn set_discoverable(
        &mut self,
        enabled: bool,
        timeout_s: u16,
    ) -> Result<(), DbusError> {
        let now = Instant::now();
        if enabled {
            self.state.mode.request_enable_pairing(timeout_s, now);
            self.pump_mode_machine()
        } else {
            if self.state.adapter.is_none() && self.state.mode.in_flight.is_none() {
                self.state.mode.abort_pairing_state();
                return Err(DbusError::NoAdapter);
            }
            self.state.mode.request_disable_pairing(true);
            self.pump_mode_machine()
        }
    }

    fn dispatch_mode_step(
        &mut self,
        goal: ModeGoal,
        step: ModeStep,
        is_retry: bool,
        now: Instant,
    ) -> Result<(), DbusError> {
        let adapter_path = match self.state.adapter_path_or_err() {
            Ok(p) => p,
            Err(DbusError::NoAdapter) if matches!(goal, ModeGoal::EnablePairing { .. }) => {
                if let Err(e) = self.refresh_managed_objects_internal(false) {
                    if e.is_transport_fatal() {
                        return Err(e);
                    }
                }
                match self.state.adapter_path_or_err() {
                    Ok(p) => p,
                    Err(e) => {
                        self.state.handle_mode_step_failure(goal, step, e, now);
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                self.state.handle_mode_step_failure(goal, step, e, now);
                return Ok(());
            }
        };
        if is_retry {
            let max = match goal {
                ModeGoal::EnablePairing { .. } => DISCOVERABLE_MAX_RETRIES,
                ModeGoal::DisablePairing { .. } | ModeGoal::ClearPairable => DISABLE_MAX_RETRIES,
                ModeGoal::Idle => 0,
            };
            eprintln!(
                "mzdd: bluez retrying {} ({}/{max})",
                step.label(),
                self.state.mode.retries_used
            );
        }
        let serial = self.send_property_set_async(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            step.property_name(),
            step.property_value(),
        )?;
        self.state.mode.set_in_flight(serial, step, goal, now);
        Ok(())
    }

    pub(super) fn pump_mode_machine(&mut self) -> Result<(), DbusError> {
        for _ in 0..MAX_PUMP_ITERS {
            let now = Instant::now();
            self.state.check_mode_timeout(now);
            if self.state.mode.in_flight.is_none() {
                if let Some((goal, step, is_retry)) = self.state.mode.ready_step(now) {
                    self.dispatch_mode_step(goal, step, is_retry, now)?;
                } else {
                    break;
                }
            }
            if self.state.mode.in_flight.is_none() {
                continue;
            }
            self.drain_socket_nonblocking()?;
            while let Some(msg) = self.deferred.pop_front() {
                self.handle_incoming(msg)?;
            }
            if self.state.mode.in_flight.is_some() {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn poll(&mut self) -> Result<Vec<BluezDbusEvent>, DbusError> {
        self.drain_socket_nonblocking()?;
        while let Some(msg) = self.deferred.pop_front() {
            self.handle_incoming(msg)?;
        }
        while let Some(path) = self.state.pending_trust_paths.pop_front() {
            if let Err(e) =
                self.set_property(&path, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(true))
            {
                if e.is_transport_fatal() {
                    return Err(e);
                }
                eprintln!("mzdd: bluez trust warn {path}: {e}");
            } else {
                if let Some(d) = self.state.devices.get_mut(&path) {
                    d.trusted = true;
                }
                eprintln!("mzdd: bluez device trusted path={path}");
            }
        }
        if self.state.mode.take_pending_clear_pairable() {
            self.state.mode.request_clear_pairable();
        }
        self.pump_mode_machine()?;
        Ok(self.state.drain_events())
    }
}
