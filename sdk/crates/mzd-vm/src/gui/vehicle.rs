// SPDX-License-Identifier: GPL-3.0-or-later
//! Vehicle controls for [`MzdVmGui`].
#![forbid(unsafe_code)]

use super::{MzdVmGui, ToastTone};
use mzd_protocol::{
    CameraSignalState, IgnitionState, MzdFlags, ReverseSource, SimInject, VehicleGear,
    VideoStandard,
};

impl MzdVmGui {
    pub(super) fn apply_reverse(&mut self, engaged: bool) {
        self.send_inject(SimInject::Reverse {
            engaged,
            source: ReverseSource::Sim,
        });
        self.log
            .push(if engaged { "Reverse on" } else { "Reverse off" });
        self.set_toast(
            if engaged {
                "Reverse engaged (FMVSS 111)"
            } else {
                "Reverse disengaged"
            },
            if engaged {
                ToastTone::Alert
            } else {
                ToastTone::Info
            },
        );
    }

    pub(super) fn apply_night(&mut self, night_mode: bool) {
        self.send_inject(SimInject::Illumination {
            night_mode,
            dimmer_level: if night_mode { 30 } else { 80 },
        });
        self.set_toast(
            if night_mode {
                "Illumination set to Night (30%)"
            } else {
                "Illumination set to Day (80%)"
            },
            ToastTone::Info,
        );
    }

    pub(super) fn apply_acc(&mut self, on: bool) {
        self.send_inject(SimInject::Acc {
            on,
            ignition: if on {
                IgnitionState::Run
            } else {
                IgnitionState::Off
            },
        });
        self.log.push(if on {
            "ACC ignition on"
        } else {
            "ACC ignition off"
        });
        if on && self.guest.has_managed_guest && self.guest.poll_controller().exit_code().is_some()
        {
            self.guest.prev_acc_on = true;
            self.restart_guest("ACC On", true);
            return;
        }
        self.set_toast(
            if on {
                "ACC ignition on"
            } else {
                "ACC ignition off (quiescing)"
            },
            if on {
                ToastTone::Success
            } else {
                ToastTone::Alert
            },
        );
    }

    pub(super) fn cycle_camera_signal(&mut self) {
        let next = match self.snap.camera_sig_state {
            0 => CameraSignalState::Locked,
            2 => CameraSignalState::NoSignal,
            _ => CameraSignalState::Unknown,
        };
        self.send_inject(SimInject::CameraSignal {
            signal: next,
            standard: VideoStandard::Ntsc,
            power_good: next == CameraSignalState::Locked,
        });
        match next {
            CameraSignalState::Locked => self.set_toast("Camera signal locked", ToastTone::Success),
            CameraSignalState::NoSignal => self.set_toast("Camera signal lost", ToastTone::Alert),
            CameraSignalState::Unknown => {
                self.set_toast("Camera signal set to Auto", ToastTone::Info)
            }
        }
    }

    pub(super) fn set_steering_deg(&mut self, deg: i32) {
        let clamped = deg.clamp(-45, 45);
        let cur_deg = ((f32::from(self.snap.steering_deg_x10) * 0.1).round() as i32).clamp(-45, 45);
        if clamped == cur_deg {
            return;
        }
        let steer_x10 = (clamped * 10) as i16;
        self.snap.steering_deg_x10 = steer_x10;
        let gear = VehicleGear::try_from(self.snap.gear).unwrap_or(VehicleGear::Park);
        self.send_inject(SimInject::Vehicle {
            speed_kph_x10: self.snap.speed_kph_x10,
            steering_deg_x10: steer_x10,
            gear,
            parking_brake: self.snap.has_flag(MzdFlags::PARKING_BRAKE),
        });
    }
}
