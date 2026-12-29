// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-overhead simulator hook trait for [`super::MzdRuntimeServer`] (`mzd-vm` virtual CMU).

use crate::engine::{EngineStepOutput, MzdCoreEngine};
use mzd_protocol::{HalAck, IgnitionState, SimInject, VehicleGear};

/// Minimal engine state captured immediately before `SimInject` executes.
#[derive(Debug, Clone, Copy)]
pub struct PreInjectSnapshot {
    pub was_run: bool,
    pub prev_gear: VehicleGear,
    pub prev_parking_disp_req: bool,
}

impl PreInjectSnapshot {
    pub(super) fn capture(engine: &MzdCoreEngine) -> Self {
        Self {
            was_run: engine.power.acc_on() && engine.power.ignition == IgnitionState::Run,
            prev_gear: engine.vehicle_gear(),
            prev_parking_disp_req: engine.parking_sensors().is_display_requested(),
        }
    }
}

/// Optional simulator command/SHM ordering hooks used by `mzd-vm` (no-op on hardware `mzdd`).
pub trait SimCommandHook {
    fn pre_sim_inject(&mut self, _engine: &MzdCoreEngine, _inj: &SimInject) -> Result<(), HalAck> {
        Ok(())
    }

    fn post_sim_inject(
        &mut self,
        _engine: &mut MzdCoreEngine,
        _inj: &SimInject,
        _pre: &PreInjectSnapshot,
        _now_ms: u64,
        _out: &mut EngineStepOutput,
    ) {
    }

    fn before_shm_publish(&mut self, _engine: &MzdCoreEngine, _now_ms: u64) {}

    fn after_shm_publish(&mut self, _engine: &MzdCoreEngine, _now_ms: u64) {}
}

pub(super) struct NoopSimHook;

impl SimCommandHook for NoopSimHook {}

pub(super) struct PreAckFnHook<F>(pub(super) F);

impl<F: FnMut(&MzdCoreEngine, u64)> SimCommandHook for PreAckFnHook<F> {
    fn after_shm_publish(&mut self, engine: &MzdCoreEngine, now_ms: u64) {
        (self.0)(engine, now_ms);
    }
}
