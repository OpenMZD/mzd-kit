// SPDX-License-Identifier: GPL-3.0-or-later
//! Vehicle controls and optional parking camera preview handlers for [`MzdVmGui`].
#![forbid(unsafe_code)]

use super::{MzdVmGui, ToastTone};
use crate::sim_server::{CameraProfile, CameraSelector};
use mzd_protocol::{
    CameraSignalState, IgnitionState, MzdFlags, ReverseSource, SimInject, VehicleGear,
    VideoStandard,
};
use std::time::Instant;

impl MzdVmGui {
    pub(super) fn apply_reverse(&mut self, engaged: bool) {
        if self.camera_selector.is_some() && engaged && self.snap.has_flag(MzdFlags::PARKING_BRAKE)
        {
            self.send_inject(SimInject::Vehicle {
                speed_kph_x10: 0,
                steering_deg_x10: self.snap.steering_deg_x10,
                gear: VehicleGear::try_from(self.snap.gear).unwrap_or_default(),
                parking_brake: false,
            });
        }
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

    pub(super) fn camera_profile(&self) -> Option<CameraProfile> {
        self.camera_selector.as_ref().map(CameraSelector::selected)
    }

    pub(super) fn set_camera_profile(&mut self, profile: CameraProfile) {
        let Some(selector) = &self.camera_selector else {
            return;
        };
        if selector.selected() == profile {
            return;
        }
        selector.select(profile);
        let label = match profile {
            CameraProfile::Rear => "Rear camera only · R for Reverse",
            CameraProfile::Surround => "360° camera · V for View",
        };
        self.log.push(label);
        self.set_toast(label, ToastTone::Info);
    }

    pub(super) fn cycle_camera_profile(&mut self) {
        if let Some(current) = self.camera_profile() {
            self.set_camera_profile(match current {
                CameraProfile::Rear => CameraProfile::Surround,
                CameraProfile::Surround => CameraProfile::Rear,
            });
        }
    }

    pub(super) fn request_camera_view(&mut self) {
        if self.camera_profile() != Some(CameraProfile::Surround) {
            return;
        }
        if self.snap.is_reverse() {
            self.set_toast(
                "Reverse active · Press Enter to change rear view",
                ToastTone::Info,
            );
        } else if self.snap.ignition != IgnitionState::Run as u8 {
            self.set_toast("Switch on the ignition to use VIEW", ToastTone::Info);
        } else if let Some(selector) = &self.camera_selector {
            selector.press_view();
            self.log.push("360° View · Toggle");
        }
    }

    pub(super) fn parking_gear(&mut self, gear: VehicleGear, speed_kph_x10: u16) {
        if self.camera_selector.is_none() {
            return;
        }
        if gear == VehicleGear::Reverse {
            self.apply_reverse(true);
            return;
        }
        // Set the destination before releasing the independent Reverse signal.
        // This lets the module distinguish a shift to Drive from a shift to Park.
        self.send_inject(SimInject::Vehicle {
            speed_kph_x10,
            steering_deg_x10: self.snap.steering_deg_x10,
            gear,
            parking_brake: gear == VehicleGear::Park,
        });
        if self.snap.is_reverse() {
            self.apply_reverse(false);
        }
    }

    pub(super) fn cycle_parking_speed(&mut self) {
        if self.snap.is_reverse() {
            self.set_toast("Select Drive to change speed", ToastTone::Info);
            return;
        }
        let speed = match self.snap.speed_kph_x10 {
            0 => 50,
            1..=149 => 150,
            _ => 0,
        };
        self.parking_gear(VehicleGear::Drive, speed);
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
        if self.snap.is_drm_failover() {
            let now = Instant::now();
            if self.frames.optimistic_reverse_update(
                now,
                &self.run_dir,
                self.display_reader.as_ref(),
                &self.snap,
                self.guest.state,
            ) {
                self.hud.sync(
                    now,
                    self.frames.displayed_fps,
                    self.frames.last_source,
                    self.snap.seq,
                    false,
                );
                self.sync_next_wake();
            }
        }
    }
}
