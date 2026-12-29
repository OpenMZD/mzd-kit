// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning rear backup camera signal controller (`CameraSignalState`, persistence latch, and HAL events).

use super::state::MzdCoreEngine;
use super::types::{err_ack, ok_ack, EngineStepOutput};
use crate::bus::HwBusCommand;
use crate::flight::FlightRecorder;
use mzd_protocol::{
    AckStatus, CameraMode, CameraModeAccess, CameraModeStatus, CameraSignalState, HalAck, HalEvent,
    VideoStandard,
};

/// Owns rear camera signal lock state and persisted first-detection latch.
pub(super) struct CameraController {
    pub(super) mode: CameraModeStatus,
    signal: CameraSignalState,
    /// Persisted & RAM-latched once `CameraSignalState::Locked` is ever observed so
    /// `CameraPowerPolicy` keeps the 6 V rear camera rail warm `< 15 km/h` across
    /// `IDLE_STREAMOFF` (`cam_signal: Locked -> Unknown`) and across reboots.
    ever_detected: bool,
    standard: VideoStandard,
    power_good: bool,
}

impl CameraController {
    pub(super) const fn new(ever_detected: bool, next: CameraMode) -> Self {
        Self {
            mode: CameraModeStatus {
                boot: CameraMode::Standard,
                next,
                actual: None,
                access: CameraModeAccess::Volatile,
            },
            signal: CameraSignalState::Unknown,
            ever_detected,
            standard: VideoStandard::Ntsc,
            power_good: true,
        }
    }

    #[inline]
    pub(super) const fn signal(&self) -> CameraSignalState {
        self.signal
    }

    #[inline]
    pub(super) const fn ever_detected(&self) -> bool {
        self.ever_detected
    }

    #[inline]
    pub(super) fn is_detected(&self) -> bool {
        self.ever_detected || self.signal == CameraSignalState::Locked
    }

    #[inline]
    pub(super) const fn to_hal_event(&self) -> HalEvent {
        HalEvent::Camera {
            signal: self.signal,
            standard: self.standard,
            power_good: self.power_good,
        }
    }

    /// Ingest a live camera signal state transition from `/run/mzd/camera.shm`.
    /// Returns `true` when first-time camera detection latched on this call.
    pub(super) fn on_signal_state(
        &mut self,
        signal: CameraSignalState,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> bool {
        let newly_detected = signal == CameraSignalState::Locked && !self.ever_detected;
        if newly_detected {
            self.ever_detected = true;
            out.persistence.hw_prefs = true;
            flight.record(
                now_ms,
                "camera",
                "camera_detected latched (persisting hw-prefs)",
            );
        }
        if self.signal != signal {
            self.signal = signal;
            out.hal_events.push(self.to_hal_event());
        }
        newly_detected
    }

    /// Apply a simulator-injected camera signal snapshot.
    pub(super) fn on_sim_signal(
        &mut self,
        signal: CameraSignalState,
        standard: VideoStandard,
        power_good: bool,
        out: &mut EngineStepOutput,
    ) {
        if signal == CameraSignalState::Locked && !self.ever_detected {
            self.ever_detected = true;
            out.persistence.hw_prefs = true;
        }
        self.signal = signal;
        self.standard = standard;
        self.power_good = power_good;
        out.hal_events.push(self.to_hal_event());
    }
}

impl MzdCoreEngine {
    pub(super) fn sync_camera_power(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let detected = self.cam.is_detected();
        let camera_power_sleep = !self.power.display_power_mode().is_awake()
            || (self.power.is_safe_shutdown_seen() && !self.power.is_safe_shutdown_pending());
        let speed_x10 = self.telem.speed_kph_x10();
        if let Some(en) =
            self.cam_pwr
                .evaluate(now_ms, rev, camera_power_sleep, detected, speed_x10)
        {
            self.flight.record(
                now_ms,
                "camera",
                &format!("power_en={en} rev={rev} detected={detected} speed_x10={speed_x10}"),
            );
            out.bus_tx.push(HwBusCommand::CameraPower(en));
        }
    }

    pub(super) fn handle_set_camera_mode(
        &self,
        mode: CameraMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if self.dual_rev.is_effective_reverse() {
            return err_ack(
                AckStatus::InhibitedByReverse,
                "camera mode blocked in Reverse",
            );
        }
        if !self.cfg.hw.has_backup_camera
            || self.cfg.boot.live_usb
            || self.cfg.hw_prefs_path.is_none()
            || self.cam.mode.access != CameraModeAccess::Persistent
        {
            return err_ack(
                AckStatus::DisabledByPolicy,
                "camera preference is read only",
            );
        }
        if !self.power.acc_on()
            || self.power.is_quiescing()
            || self.power.is_safe_shutdown_seen()
            || self.power.is_safe_shutdown_pending()
            || self.power.has_deferred_shutdown()
            || !self.telem.is_parked()
            || !self.telem.has_fresh_speed(now_ms)
        {
            return err_ack(
                AckStatus::BlockedByInterlock,
                "camera mode requires a stationary vehicle with ACC on",
            );
        }
        out.persistence.camera_mode = Some(mode);
        ok_ack("camera preference queued", false)
    }

    /// Bind the preference frozen by init for this boot. A reload of mzdd must
    /// never mistake a change saved for the next boot for the active selection.
    pub fn set_camera_boot(&mut self, boot: CameraMode, access: CameraModeAccess) {
        self.cam.mode.boot = boot;
        self.cam.mode.access = access;
    }

    pub fn camera_mode_status(&self) -> CameraModeStatus {
        self.cam.mode
    }

    /// The capture producer can only report a negotiated mode. Neither
    /// persistence access nor the request is controlled by camera SHM.
    pub fn update_camera_capture(
        &mut self,
        actual: Option<CameraMode>,
        out: &mut EngineStepOutput,
    ) {
        if actual != self.cam.mode.actual && actual != Some(CameraMode::Auto) {
            self.cam.mode.actual = actual;
            out.hal_events.push(HalEvent::CameraMode(self.cam.mode));
        }
    }

    pub(crate) fn commit_camera_mode(&mut self, mode: CameraMode) -> HalEvent {
        self.cam.mode.next = mode;
        HalEvent::CameraMode(self.cam.mode)
    }
}
