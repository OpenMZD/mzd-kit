// SPDX-License-Identifier: GPL-3.0-or-later
//! Passive comparison of the camera request lines with independent shifter telemetry.
//! Nothing here controls power, video demand, the Reverse latch, or bus transmission.

use mzd_hal_mazda_gen1::vip::{
    decode_parking_assistance, decode_parking_sensor_info, GccTelemetryFrame,
    HecIlluminationStatus, TransGearFrame, VipMessage, MSG_GCC_TELEMETRY, MSG_GPIO_STATUS,
    MSG_HEC_ILLUMINATION_STATUS, MSG_PARKING_ASSISTANCE, MSG_PARKING_SENSOR_INFO,
    MSG_TRANS_GEAR_ENGINE_INFO,
};
use mzd_protocol::{MzdFlags, StateSnapshot, VehicleGear};
use mzdd_core::bus::format_hex_bytes;
use std::time::{SystemTime, UNIX_EPOCH};

// Diagnostic window only. A missing, invalid or old sample cannot corroborate a gear.
const FRESH_MS: u64 = 1500;
const REPORT_MS: u64 = 100;
// 2020-01-01T00:00:00Z in ms (matches init's 1577836800 s RTC sanity floor).
const MIN_SYNCED_UTC_MS: u64 = 1_577_836_800_000;

const EV_GPIO: u8 = 1 << 0;
const EV_VIP: u8 = 1 << 1;
const EV_TAKEOVER: u8 = 1 << 2;
const EV_GEAR_FRESH: u8 = 1 << 3;
const EV_LAMP_FRESH: u8 = 1 << 4;
const EV_VIEW_FRESH: u8 = 1 << 5;
const EV_VIEW_CHANGE: u8 = 1 << 6;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SonarObs {
    flags: u8,
    var: u8,
    zones: [u8; 6],
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RawPayload {
    len: u8,
    bytes: [u8; 16],
}

impl RawPayload {
    fn from_slice(p: &[u8]) -> Self {
        let len = p.len().min(16);
        let mut bytes = [0u8; 16];
        bytes[..len].copy_from_slice(&p[..len]);
        Self {
            len: len as u8,
            bytes,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len).min(16)]
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CameraDiagContext {
    pub(crate) snap: StateSnapshot,
    pub(crate) cam_power_en: Option<bool>,
    pub(crate) cam_demand: Option<bool>,
    pub(crate) cam_mode: u32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Evidence {
    vip_drops: u64,
    flags: u8,
    signal: u8,
    cam_power_en: Option<bool>,
    cam_demand: Option<bool>,
    cam_mode: u32,
    discrete: Option<(u8, u8)>,
    gear: Option<VehicleGear>,
    lamp: Option<bool>,
    view: Option<(u8, u8)>,
    raw_0102: Option<RawPayload>,
    sonar: Option<SonarObs>,
    equipment: Option<(Option<bool>, Option<bool>)>,
    settings: Option<[u8; 5]>,
}

impl Evidence {
    #[inline]
    const fn flag(&self, bit: u8) -> bool {
        (self.flags & bit) != 0
    }

    #[inline]
    fn set_flag(&mut self, bit: u8, on: bool) {
        if on {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    fn context(&self) -> &'static str {
        let takeover = self.flag(EV_TAKEOVER);
        let gear_fresh = self.flag(EV_GEAR_FRESH);
        let lamp_fresh = self.flag(EV_LAMP_FRESH);
        let view_change = self.flag(EV_VIEW_CHANGE);
        if !takeover && !view_change && !(gear_fresh && self.gear == Some(VehicleGear::Reverse)) {
            return "idle";
        }
        let gear = self.gear.filter(|_| gear_fresh);
        let lamp = self.lamp.filter(|_| lamp_fresh);
        match (gear, lamp) {
            (Some(VehicleGear::Reverse), _) if !takeover => "gear_without_takeover",
            (Some(VehicleGear::Reverse), Some(true)) => "reverse_corroborated",
            (Some(VehicleGear::Reverse), Some(false)) => "conflict",
            (Some(VehicleGear::Reverse), None) => "reverse_gear",
            (None | Some(VehicleGear::Unknown), _) => "unknown",
            (_, Some(true)) => "conflict",
            (_, Some(false)) if view_change => "view_candidate",
            _ => "non_reverse_gear",
        }
    }
}

fn synced_utc_ms() -> Option<u64> {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    let ms = u64::try_from(ms).ok()?;
    (ms >= MIN_SYNCED_UTC_MS).then_some(ms)
}

#[derive(Default)]
pub(crate) struct CameraDiag {
    state: Evidence,
    previous: Option<Evidence>,
    gear_ms: Option<u64>,
    lamp_ms: Option<u64>,
    view_ms: Option<u64>,
    changed_ms: Option<u64>,
    sonar_ms: Option<u64>,
    discrete_ms: Option<u64>,
    settings_ms: Option<u64>,
    next_ms: u64,
    changes: u32,
}

impl CameraDiag {
    pub(crate) fn from_env() -> Option<Self> {
        match std::env::var_os("MZD_CAMERA_DIAGNOSTICS") {
            Some(v) if v == "1" => Some(Self::default()),
            Some(v) if v != "0" => {
                eprintln!("mzdd: expected MZD_CAMERA_DIAGNOSTICS=0 or 1, disabled");
                None
            }
            _ => None,
        }
    }

    pub(crate) fn begin_batch(&mut self, drops: u64) {
        if drops != self.state.vip_drops {
            // The producer discards the oldest frames on overflow. A sample before
            // that gap cannot substantiate the gear, lamp, view or sonar on the other side.
            self.state = Evidence {
                vip_drops: drops,
                equipment: self.state.equipment,
                ..Evidence::default()
            };
            self.gear_ms = None;
            self.lamp_ms = None;
            self.view_ms = None;
            self.changed_ms = None;
            self.sonar_ms = None;
            self.discrete_ms = None;
            self.settings_ms = None;
        }
    }

    pub(crate) fn receive(&mut self, msg: &VipMessage, ms: u64) {
        let p = msg.payload_slice();
        match msg.msg_id {
            MSG_GPIO_STATUS if p.len() >= 4 => {
                self.state.discrete = Some((p[3], p[1]));
                self.discrete_ms = Some(ms);
            }
            MSG_TRANS_GEAR_ENGINE_INFO => {
                if let Some(frame) =
                    TransGearFrame::decode(p).filter(|frame| frame.lever_pos_raw.is_some())
                {
                    self.state.gear = Some(frame.lever_gear);
                    self.gear_ms = Some(ms);
                }
            }
            MSG_HEC_ILLUMINATION_STATUS if HecIlluminationStatus::decode(p).is_some() => {
                // Strictly binary 0/1; treat SNA (e.g. 0xFF) or non-binary bytes as unknown.
                self.state.lamp = match p[1] {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                };
                self.lamp_ms = self.state.lamp.map(|_| ms);
            }
            MSG_PARKING_ASSISTANCE => {
                self.state.raw_0102 = Some(RawPayload::from_slice(p));
                if let Some(obs) = decode_parking_assistance(p) {
                    let view = (obs.view_system_status, obs.camera_view_status);
                    // A first observation, SNA or replay after a long gap is not a switch.
                    if let Some(old) = self.state.view.filter(|&old| old != view) {
                        self.changed_ms = (self
                            .view_ms
                            .is_some_and(|t| ms.saturating_sub(t) <= FRESH_MS)
                            && ![old.0, old.1, view.0, view.1].contains(&0xff))
                        .then_some(ms);
                    }
                    self.state.view = Some(view);
                    self.view_ms = Some(ms);
                }
            }
            MSG_PARKING_SENSOR_INFO => {
                if let Some(obs) = decode_parking_sensor_info(p) {
                    self.state.sonar = Some(SonarObs {
                        flags: obs.status_flags,
                        var: obs.sys_variation,
                        zones: obs.zones,
                    });
                    self.sonar_ms = Some(ms);
                }
            }
            MSG_GCC_TELEMETRY => {
                if let Some(GccTelemetryFrame::CmuConnectivityPage1 {
                    top_view,
                    rear_wide_view,
                    ..
                }) = GccTelemetryFrame::decode(p)
                {
                    self.state.equipment = Some((top_view, rear_wide_view));
                }
            }
            // Static catalogue only. Preserve the mask and four opaque response bytes.
            0x0148 => {
                if let Ok(raw) = p.try_into() {
                    self.state.settings = Some(raw);
                    self.settings_ms = Some(ms);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn report(&mut self, ms: u64, ctx: CameraDiagContext) {
        let snap = ctx.snap;
        let age = |t: Option<u64>| t.map(|at| ms.saturating_sub(at));
        let fresh = |t| age(t).is_some_and(|a| a <= FRESH_MS);
        let s = &mut self.state;
        s.set_flag(EV_GPIO, snap.has_flag(MzdFlags::REVERSE_GPIO));
        s.set_flag(EV_VIP, snap.has_flag(MzdFlags::REVERSE_VIP));
        s.set_flag(EV_TAKEOVER, snap.is_reverse());
        s.signal = snap.camera_sig_state;
        s.cam_power_en = ctx.cam_power_en;
        s.cam_demand = ctx.cam_demand;
        s.cam_mode = ctx.cam_mode;
        s.set_flag(EV_GEAR_FRESH, fresh(self.gear_ms));
        s.set_flag(EV_LAMP_FRESH, fresh(self.lamp_ms));
        s.set_flag(EV_VIEW_FRESH, fresh(self.view_ms));
        s.set_flag(EV_VIEW_CHANGE, fresh(self.changed_ms));
        if self.previous != Some(*s) {
            self.previous = Some(*s);
            self.changes = self.changes.saturating_add(1);
        }
        if self.changes == 0 || ms < self.next_ms {
            return;
        }
        let raw_0102_hex = s
            .raw_0102
            .map_or_else(|| "none".to_string(), |r| format_hex_bytes(r.as_slice()));
        let utc_ms = synced_utc_ms();
        eprintln!(
            "CAMERA_HW: t_ms={ms} utc_ms={utc_ms:?} context={} gpio43={} vip_latched={} takeover={} cam_power_en={:?} cam_demand={:?} cam_mode={} signal={} vip_drops={} vip_raw_pg={:?} vip_age_ms={:?} gear={:?} gear_age_ms={:?} lamp={:?} lamp_age_ms={:?} view_sys_cam={:?} raw_0102={raw_0102_hex} view_age_ms={:?} change_age_ms={:?} sonar_flags={:?} sonar_var={:?} sonar_zones={:?} sonar_age_ms={:?} top_wide={:?} settings_0148={:?} settings_age_ms={:?} speed_x10={} ignition={} brake={} coalesced={}",
            s.context(),
            s.flag(EV_GPIO),
            s.flag(EV_VIP),
            s.flag(EV_TAKEOVER),
            s.cam_power_en,
            s.cam_demand,
            s.cam_mode,
            s.signal,
            s.vip_drops,
            s.discrete,
            age(self.discrete_ms),
            s.gear,
            age(self.gear_ms),
            s.lamp,
            age(self.lamp_ms),
            s.view,
            age(self.view_ms),
            age(self.changed_ms),
            s.sonar.map(|v| v.flags),
            s.sonar.map(|v| v.var),
            s.sonar.map(|v| v.zones),
            age(self.sonar_ms),
            s.equipment,
            s.settings,
            age(self.settings_ms),
            snap.speed_kph_x10,
            snap.ignition,
            snap.has_flag(MzdFlags::PARKING_BRAKE),
            self.changes - 1
        );
        self.changes = 0;
        self.next_ms = ms.saturating_add(REPORT_MS);
    }
}
