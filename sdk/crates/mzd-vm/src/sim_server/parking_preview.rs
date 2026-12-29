// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in desktop fixture for a camera module that delivers a single, composed RGB565 image.
//! View numbers are local to this fixture. They make no claim about real camera status bytes.

use super::parking_scenes;
use mzd_protocol::{
    PARKING_STATUS_ACTIVE, PARKING_VALID_VIEW_0102, ParkingSensorsEvent, VEH_CAP_BLK_BF04,
    VEH_CAP_BLK_BF11_P1, VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW, VEH_CAP_FEAT_TOP_VIEW,
    VehicleCapabilitiesEvent, VehicleGear,
};
use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Equipment in the simulated vehicle, independent of the selected camera angle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CameraProfile {
    Rear,
    Surround,
}

impl CameraProfile {
    pub(super) fn initial() -> io::Result<Self> {
        match std::env::var("MZD_VM_CAMERA_PROFILE") {
            Err(std::env::VarError::NotPresent) => Ok(Self::Surround),
            Ok(value) if value == "360" => Ok(Self::Surround),
            Ok(value) if value == "rear" => Ok(Self::Rear),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MZD_VM_CAMERA_PROFILE must be rear or 360",
            )),
        }
    }

    pub(super) fn configure(
        self,
        caps: &mut VehicleCapabilitiesEvent,
        parking: &mut ParkingSensorsEvent,
        reverse: bool,
        show_front: bool,
    ) {
        caps.observed_blocks_mask |= VEH_CAP_BLK_BF04 | VEH_CAP_BLK_BF11_P1;
        caps.feature_flags &= !(VEH_CAP_FEAT_TOP_VIEW | VEH_CAP_FEAT_REAR_WIDE_VIEW);
        // Sonar is separate equipment. A camera change must preserve injected zones.
        if self == Self::Surround {
            caps.feature_flags |= VEH_CAP_FEAT_TOP_VIEW | VEH_CAP_FEAT_REAR_WIDE_VIEW;
            parking.valid_mask |= PARKING_VALID_VIEW_0102;
            parking.camera_view_status = if reverse {
                1
            } else if show_front {
                3
            } else {
                0
            };
        } else {
            parking.valid_mask &= !PARKING_VALID_VIEW_0102;
            parking.camera_view_status = 0;
        }
        parking.view_system_status = u8::from(parking.camera_view_status != 0);
    }
}

// Only the built-in simulator and its GUI share this control. The Guest receives
// ordinary capabilities and parking events. Nothing is written to the vehicle bus.
#[derive(Clone)]
pub(crate) struct CameraSelector {
    surround: Arc<AtomicBool>,
    toggle: Arc<AtomicBool>,
}

impl CameraSelector {
    pub(crate) fn selected(&self) -> CameraProfile {
        if self.surround.load(Ordering::Relaxed) {
            CameraProfile::Surround
        } else {
            CameraProfile::Rear
        }
    }

    #[cfg(any(feature = "gui", test))]
    pub(crate) fn select(&self, profile: CameraProfile) {
        self.surround
            .store(profile == CameraProfile::Surround, Ordering::Relaxed);
    }

    #[cfg(any(feature = "gui", test))]
    pub(crate) fn press_view(&self) {
        self.toggle.fetch_xor(true, Ordering::Relaxed);
    }
}

// The factory module runs the forward timer. Simulate it once, on the VM's
// monotonic clock, so a layout change or a Guest reconnect cannot restart it.
const SPEED_THRESHOLD: u16 = 150; // tenths of a km/h
const LOOK_MS: u64 = 8_000;
const SESSION_MS: u64 = 270_000;

struct ForwardSession {
    started_ms: u64,
    high_speed_start: bool,
}

impl ForwardSession {
    fn new(now_ms: u64, speed: u16) -> Self {
        Self {
            started_ms: now_ms,
            high_speed_start: speed >= SPEED_THRESHOLD,
        }
    }

    fn expired(&mut self, now_ms: u64, speed: u16) -> bool {
        let age = now_ms.saturating_sub(self.started_ms);
        if self.high_speed_start && age < LOOK_MS {
            return false;
        }
        self.high_speed_start = false;
        age >= SESSION_MS || speed >= SPEED_THRESHOLD
    }
}

fn setting(name: &str, default: bool) -> io::Result<bool> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(default),
        Ok(v) if v == "0" => Ok(false),
        Ok(v) if v == "1" => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be 0 or 1"),
        )),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Vehicle {
    pub reverse: bool,
    pub ignition_on: bool,
    pub gear: VehicleGear,
    pub speed: u16,
    pub parking_brake: bool,
}

pub(super) enum Trigger {
    Tick,
    GearChange,
    IgnitionOn,
    ReverseEdge,
    Obstruction,
    Selection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    TopRear,
    RearWide,
    TopFront,
    FrontWide,
    Sides,
    RearOnly,
    TopRearRhd,
    TopFrontRhd,
}

impl Layout {
    pub(super) fn select(
        reverse: bool,
        ignition_on: bool,
        obs: &ParkingSensorsEvent,
    ) -> Option<Self> {
        let active = obs.has_view() && obs.view_system_status == 1;
        if reverse {
            return Some(if active && obs.camera_view_status == 2 {
                Self::RearWide
            } else {
                Self::TopRear
            });
        }
        if !ignition_on || !active {
            return None;
        }
        match obs.camera_view_status {
            3 => Some(Self::TopFront),
            4 => Some(Self::FrontWide),
            5 => Some(Self::Sides),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct PreviewConfig {
    pub(super) profile: CameraProfile,
    pub(super) startup: bool,
    pub(super) after_reverse: bool,
    pub(super) obstacle_popup: bool,
}

impl PreviewConfig {
    fn from_env() -> io::Result<Self> {
        Ok(Self {
            profile: CameraProfile::initial()?,
            startup: setting("MZD_VM_CAMERA_STARTUP", false)?,
            after_reverse: setting("MZD_VM_CAMERA_AFTER_REVERSE", true)?,
            obstacle_popup: setting("MZD_VM_CAMERA_OBSTACLES", true)?,
        })
    }
}

// Use an ordinary camera-sized RGB565 ring for both camera profiles. Every procedural
// layout is rendered once at startup, before the simulated HAL goes live, so there is
// zero disk I/O or per-frame rendering overhead on a gear change.
pub(super) struct CameraPreview {
    frames: [Vec<u8>; 8],
    pub(super) profile: CameraProfile,
    pub(super) selector: CameraSelector,
    startup: bool,
    after_reverse: bool,
    obstacle_popup: bool,
    forward: Option<ForwardSession>,
    remembered: u8,
}

impl CameraPreview {
    pub(super) fn new(
        caps: &mut VehicleCapabilitiesEvent,
        parking: &mut ParkingSensorsEvent,
    ) -> io::Result<Self> {
        let cfg = PreviewConfig::from_env()?;
        Ok(Self::from_config(cfg, caps, parking))
    }

    pub(super) fn from_config(
        cfg: PreviewConfig,
        caps: &mut VehicleCapabilitiesEvent,
        parking: &mut ParkingSensorsEvent,
    ) -> Self {
        let frames = parking_scenes::render_all_frames();

        caps.feature_flags |= VEH_CAP_FEAT_PSM;
        caps.psm_type = 1;
        parking.status_flags = PARKING_STATUS_ACTIVE;
        parking.zones = [2, 4, 2, 0, 0, 0];
        cfg.profile.configure(caps, parking, false, cfg.startup);
        Self {
            frames,
            profile: cfg.profile,
            selector: CameraSelector {
                surround: Arc::new(AtomicBool::new(cfg.profile == CameraProfile::Surround)),
                toggle: Arc::new(AtomicBool::new(false)),
            },
            startup: cfg.startup,
            after_reverse: cfg.after_reverse,
            obstacle_popup: cfg.obstacle_popup,
            forward: (cfg.startup && cfg.profile == CameraProfile::Surround)
                .then(|| ForwardSession::new(0, 0)),
            remembered: 3,
        }
    }

    pub(super) fn update(
        &mut self,
        car: Vehicle,
        parking: &mut ParkingSensorsEvent,
        now_ms: u64,
        event: Trigger,
    ) {
        let toggle =
            matches!(event, Trigger::Tick) && self.selector.toggle.swap(false, Ordering::Relaxed);
        if self.profile != CameraProfile::Surround {
            self.forward = None;
            return;
        }
        // Raw telemetry outside the fixture vocabulary remains observable until
        // a real preview trigger takes over. It cannot select a forward picture.
        if parking.has_view()
            && parking.view_system_status > 1
            && !toggle
            && matches!(event, Trigger::Selection | Trigger::Tick)
        {
            self.forward = None;
            return;
        }
        // A reset explicitly clears the observation, even though the rear
        // image still has hardware priority in Layout::select.
        if matches!(event, Trigger::Selection) && !parking.has_view() {
            self.forward = None;
            return;
        }
        let mut view = if parking.has_view() && parking.view_system_status == 1 {
            parking.camera_view_status
        } else {
            0
        };
        if car.reverse {
            self.forward = None;
            if matches!(event, Trigger::ReverseEdge) || (parking.has_view() && view != 2) {
                view = 1;
            }
        } else {
            let slow = car.speed < SPEED_THRESHOLD;
            let driving = matches!(car.gear, VehicleGear::Drive | VehicleGear::Low);
            if !car.ignition_on
                || matches!(event, Trigger::GearChange) && car.gear == VehicleGear::Park
            {
                view = 0;
            } else if matches!(event, Trigger::ReverseEdge) {
                view = if self.after_reverse && driving && slow {
                    3
                } else {
                    0
                };
            } else if toggle {
                view = if self.forward.is_some() {
                    0
                } else {
                    self.remembered
                };
            } else if matches!(event, Trigger::IgnitionOn) && self.startup && slow
                || matches!(event, Trigger::Obstruction)
                    && self.obstacle_popup
                    && self.forward.is_none()
                    && slow
                    && driving
                    && !car.parking_brake
            {
                view = 3;
            }
            if (3..=5).contains(&view) {
                let session = self
                    .forward
                    .get_or_insert_with(|| ForwardSession::new(now_ms, car.speed));
                if session.expired(now_ms, car.speed) {
                    view = 0;
                } else {
                    self.remembered = view;
                }
            } else {
                view = 0;
            }
            if view == 0 {
                self.forward = None;
            }
        }
        if view != 0 {
            parking.valid_mask |= PARKING_VALID_VIEW_0102;
        }
        parking.camera_view_status = view;
        parking.view_system_status = u8::from(view != 0);
    }

    pub(super) fn frame(&self, layout: Layout) -> &[u8] {
        &self.frames[layout as usize]
    }

    pub(super) fn layout(
        &self,
        reverse: bool,
        ignition_on: bool,
        parking: &ParkingSensorsEvent,
        rhd: bool,
    ) -> Option<Layout> {
        match self.profile {
            CameraProfile::Rear => reverse.then_some(Layout::RearOnly),
            CameraProfile::Surround => match Layout::select(reverse, ignition_on, parking) {
                Some(Layout::TopRear) if rhd => Some(Layout::TopRearRhd),
                Some(Layout::TopFront) if rhd => Some(Layout::TopFrontRhd),
                layout => layout,
            },
        }
    }
}
