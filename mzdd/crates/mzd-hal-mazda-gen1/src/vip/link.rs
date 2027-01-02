// SPDX-License-Identifier: GPL-3.0-or-later
//! Stateful Renesas VIP SPI link controller ([`VipLinkState`]) combining direct stateless RX
//! decoder dispatch with owning stateful sub-controllers ([`VipSwitchTracker`],
//! [`Hud0134CapsTracker`], [`AmpStatus2LayoutTracker`]).

use super::audio_tau::{
    rx_amp_status_1, rx_entertainment_mute, rx_last_mode, rx_radio_channel, rx_radio_status,
    rx_sound_select_status, rx_tau_status, rx_vol_mgr_status, AmpStatus2LayoutTracker,
};
use super::body_safety::{
    rx_bsm_blind_spot_status, rx_ccm_information, rx_dsc_control_status, rx_fbcm_info_group,
    rx_gateway_information_1, rx_keyless_control_status, rx_rcm_airbag_seatbelt_status,
    rx_scbs_control_status, rx_smart_brake_system_status, rx_smart_keyless_key_id,
    rx_tpms_lamp_control, rx_wiper_lights_turn_status,
};
use super::constants::{
    MSG_ALL_BUTTONS_RELEASED, MSG_AMP_STATUS_1, MSG_AMP_STATUS_2, MSG_AM_GET_LAST_MODE,
    MSG_AM_GET_VOL_MGR, MSG_AM_VOL_MGR_STATUS, MSG_BATTERY_SOC, MSG_BSM_BLIND_SPOT_STATUS,
    MSG_CAN_DAY_MODE, MSG_CAN_IGNITION, MSG_CCM_CUSTOMISED, MSG_CCM_INFORMATION,
    MSG_CLUSTER_WARNINGS, MSG_COMMANDER_ROTARY_CCW, MSG_COMMANDER_ROTARY_CW, MSG_DCDC_CONTROL,
    MSG_DSC_CONTROL_STATUS, MSG_EATC_ENGINE_INFO, MSG_EATC_SIS_GROUP, MSG_ENGINE_CONF,
    MSG_ENGINE_VEHICLE_THROTTLE, MSG_ENTERTAINMENT_MUTE_STATUS, MSG_EPAS_CONTROL,
    MSG_FBCM_INFO_GROUP, MSG_FSC1_CUSTOMISED, MSG_FSC2_CUSTOMISED, MSG_GATEWAY_INFORMATION_1,
    MSG_GCC_TELEMETRY, MSG_GENERIC_VIP_POLL_REQ, MSG_GPIO_STATUS, MSG_HB_REQ, MSG_HB_RESP,
    MSG_HEC_CUSTOMISED_1, MSG_HEC_CUSTOMISED_2, MSG_HEC_DISP_CONFIG, MSG_HEC_DISP_STATUS,
    MSG_HEC_ILLUMINATION_STATUS, MSG_HEC_MULTI_SWITCH_FUEL, MSG_HUD_AUTO_BRIGHT_STATUS,
    MSG_HUD_BRIGHTNESS_STATUS, MSG_HUD_CALIBRATION_STATUS, MSG_HUD_TILT_STATUS, MSG_IDM_CYL_STATE,
    MSG_IELOOP_BARS, MSG_IELOOP_FLOW, MSG_IELOOP_TOTALS, MSG_IGNITION_STATUS_5SEC,
    MSG_KEYLESS_CONTROL_STATUS, MSG_LAST_MODE_STATUS, MSG_MIC_PWR_EN, MSG_PARKING_ASSISTANCE,
    MSG_PARKING_SENSOR_INFO, MSG_PCM_WARNING_STATUS_1, MSG_PCM_WARNING_STATUS_2,
    MSG_POWERTRAIN_DATA, MSG_POWERTRAIN_WARNINGS, MSG_POWER_HOLD_ACK, MSG_POWER_MODE,
    MSG_PT_BMS_INFO, MSG_RADIO_CHANNEL, MSG_RADIO_STATUS, MSG_RBCM_CUSTOMISED,
    MSG_RCM_AIRBAG_SEATBELT_STATUS, MSG_REGEN_CONTROL, MSG_SAFE_SHUTDOWN, MSG_SCBS_CONTROL_STATUS,
    MSG_SISS_GROUP, MSG_SMART_BRAKE_SYSTEM_STATUS, MSG_SMART_KEYLESS_KEY_ID,
    MSG_SOUND_SELECT_STATUS, MSG_SPI_COMM_READY, MSG_SSU_CUSTOMISED, MSG_SYS_HELLO,
    MSG_SYS_POWER_STATE, MSG_TAU_STATUS, MSG_TPMS_LAMP_CONTROL, MSG_TRANS_GEAR_ENGINE_INFO,
    MSG_TSR_CONTROL, MSG_VBS_READY, MSG_VIP_SELF_RESET, MSG_VOLUME_ROTARY_CCW,
    MSG_VOLUME_ROTARY_CW, MSG_WHEEL_SPEED, MSG_WIPER_LIGHTS_TURN_STATUS,
    MSG_YAW_RATE_BRAKE_CONTROL,
};
use super::eco::{
    rx_battery_soc, rx_dcdc_control, rx_idm_cyl_state, rx_ieloop_bars, rx_ieloop_flow,
    rx_ieloop_totals, rx_regen_control, rx_siss_group, rx_siss_status,
};
use super::gcc::push_gcc_events;
use super::hud_settings::{
    rx_ccm_customised, rx_fsc1_customised, rx_fsc2_customised, rx_hec_customised_1,
    rx_hec_customised_2, rx_hec_disp_config, rx_hud_auto_bright_status, rx_hud_brightness_status,
    rx_hud_calibration_status, rx_hud_tilt_status, rx_rbcm_customised, rx_ssu_customised,
    Hud0134CapsTracker,
};
use super::ignition_illum::{
    decode_can_day_mode, decode_hec_ignition_ctrl, rx_can_ignition, rx_gpio_status,
    rx_ignition_timer_5sec, rx_power_hold_ack, rx_private_can_status, rx_public_can_status,
    rx_safe_shutdown, rx_vbs_ready, rx_vip_self_reset, HecIlluminationStatus,
};
use super::parking_dynamics::{
    rx_lateral_accel_dynamics, rx_parking_sensor_info, rx_yaw_brake_dynamics,
};
use super::powertrain::{
    rx_eatc_engine_info, rx_engine_conf, rx_engine_throttle, rx_epas_control, rx_fuel_level,
    rx_powertrain_data, rx_trans_gear, rx_wheel_speed,
};
use super::switches::VipSwitchTracker;
use super::warnings::{
    rx_cluster_warnings, rx_parking_assistance, rx_pcm_warning_status_1, rx_pcm_warning_status_2,
    rx_powertrain_warnings, rx_tsr_control,
};
use super::wire::{startup_handshake_messages, AtodCalibration, VipMessage};
use mzd_protocol::RotaryId;
use mzdd_core::bus::{HwBusEvent, VehicleSettingsBusDelta};
use std::collections::VecDeque;

fn dispatch_stateless_rx(msg_id: u16, p: &[u8], out: &mut Vec<HwBusEvent>) {
    match msg_id {
        MSG_VIP_SELF_RESET => rx_vip_self_reset(p, out),
        MSG_SYS_POWER_STATE => rx_public_can_status(p, out),
        MSG_POWER_MODE => rx_private_can_status(p, out),
        MSG_POWER_HOLD_ACK => rx_power_hold_ack(p, out),
        MSG_GPIO_STATUS => rx_gpio_status(p, out),
        MSG_SAFE_SHUTDOWN => rx_safe_shutdown(p, out),
        MSG_CAN_IGNITION => rx_can_ignition(p, out),
        MSG_WHEEL_SPEED => rx_wheel_speed(p, out),
        MSG_WIPER_LIGHTS_TURN_STATUS => rx_wiper_lights_turn_status(p, out),
        MSG_PARKING_ASSISTANCE => rx_parking_assistance(p, out),
        MSG_DSC_CONTROL_STATUS => rx_dsc_control_status(p, out),
        MSG_KEYLESS_CONTROL_STATUS => rx_keyless_control_status(p, out),
        MSG_PCM_WARNING_STATUS_1 => rx_pcm_warning_status_1(p, out),
        MSG_POWERTRAIN_DATA => rx_powertrain_data(p, out),
        MSG_EATC_SIS_GROUP => rx_siss_status(p, out),
        MSG_SCBS_CONTROL_STATUS => rx_scbs_control_status(p, out),
        MSG_RCM_AIRBAG_SEATBELT_STATUS => rx_rcm_airbag_seatbelt_status(p, out),
        MSG_SMART_BRAKE_SYSTEM_STATUS => rx_smart_brake_system_status(p, out),
        MSG_BSM_BLIND_SPOT_STATUS => rx_bsm_blind_spot_status(p, out),
        MSG_REGEN_CONTROL => rx_regen_control(p, out),
        MSG_PARKING_SENSOR_INFO => rx_parking_sensor_info(p, out),
        MSG_HUD_TILT_STATUS => rx_hud_tilt_status(p, out),
        MSG_YAW_RATE_BRAKE_CONTROL => rx_yaw_brake_dynamics(p, out),
        MSG_EPAS_CONTROL => rx_epas_control(p, out),
        MSG_TRANS_GEAR_ENGINE_INFO => rx_trans_gear(p, out),
        MSG_HEC_MULTI_SWITCH_FUEL => rx_fuel_level(p, out),
        MSG_EATC_ENGINE_INFO => rx_eatc_engine_info(p, out),
        MSG_TPMS_LAMP_CONTROL => rx_tpms_lamp_control(p, out),
        MSG_ENGINE_CONF => rx_engine_conf(p, out),
        MSG_GATEWAY_INFORMATION_1 => rx_gateway_information_1(p, out),
        MSG_HEC_DISP_CONFIG => rx_hec_disp_config(p, out),
        MSG_HEC_CUSTOMISED_1 => rx_hec_customised_1(p, out),
        MSG_RBCM_CUSTOMISED => rx_rbcm_customised(p, out),
        MSG_SSU_CUSTOMISED => rx_ssu_customised(p, out),
        MSG_FSC1_CUSTOMISED => rx_fsc1_customised(p, out),
        MSG_FSC2_CUSTOMISED => rx_fsc2_customised(p, out),
        MSG_CCM_CUSTOMISED => rx_ccm_customised(p, out),
        MSG_CLUSTER_WARNINGS => rx_cluster_warnings(p, out),
        MSG_VBS_READY => rx_vbs_ready(p, out),
        MSG_IELOOP_BARS => rx_ieloop_bars(p, out),
        MSG_IELOOP_TOTALS => rx_ieloop_totals(p, out),
        MSG_TSR_CONTROL => rx_tsr_control(p, out),
        MSG_CCM_INFORMATION => rx_ccm_information(p, out),
        MSG_DCDC_CONTROL => rx_dcdc_control(p, out),
        MSG_PCM_WARNING_STATUS_2 => rx_pcm_warning_status_2(p, out),
        MSG_POWERTRAIN_WARNINGS => rx_powertrain_warnings(p, out),
        MSG_SISS_GROUP => rx_siss_group(p, out),
        MSG_ENGINE_VEHICLE_THROTTLE => rx_engine_throttle(p, out),
        MSG_BATTERY_SOC => rx_battery_soc(p, out),
        MSG_HUD_BRIGHTNESS_STATUS => rx_hud_brightness_status(p, out),
        MSG_FBCM_INFO_GROUP => rx_fbcm_info_group(p, out),
        MSG_IGNITION_STATUS_5SEC => rx_ignition_timer_5sec(p, out),
        MSG_PT_BMS_INFO => rx_lateral_accel_dynamics(p, out),
        MSG_HEC_CUSTOMISED_2 => rx_hec_customised_2(p, out),
        MSG_IDM_CYL_STATE => rx_idm_cyl_state(p, out),
        MSG_SMART_KEYLESS_KEY_ID => rx_smart_keyless_key_id(p, out),
        MSG_HUD_CALIBRATION_STATUS => rx_hud_calibration_status(p, out),
        MSG_HUD_AUTO_BRIGHT_STATUS => rx_hud_auto_bright_status(p, out),
        MSG_IELOOP_FLOW => rx_ieloop_flow(p, out),
        MSG_TAU_STATUS => rx_tau_status(p, out),
        MSG_RADIO_STATUS => rx_radio_status(p, out),
        MSG_RADIO_CHANNEL => rx_radio_channel(p, out),
        MSG_AMP_STATUS_1 => rx_amp_status_1(p, out),
        MSG_SOUND_SELECT_STATUS => rx_sound_select_status(p, out),
        MSG_ENTERTAINMENT_MUTE_STATUS => rx_entertainment_mute(p, out),
        MSG_LAST_MODE_STATUS => rx_last_mode(p, out),
        MSG_AM_VOL_MGR_STATUS => rx_vol_mgr_status(p, out),
        _ => {}
    }
}

/// Stateful Renesas VIP SPI protocol decoder producing board-neutral [`HwBusEvent`]s.
#[derive(Debug)]
pub struct VipLinkState {
    pub tx_queue: VecDeque<VipMessage>,
    switches: VipSwitchTracker,
    atod_cal: AtodCalibration,
    last_dimmer_level: u8,
    hud_0134: Hud0134CapsTracker,
    amp_status2: AmpStatus2LayoutTracker,
}

impl Default for VipLinkState {
    fn default() -> Self {
        Self::new()
    }
}

impl VipLinkState {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(32),
            switches: VipSwitchTracker::new(),
            atod_cal: AtodCalibration::default(),
            last_dimmer_level: 0,
            hud_0134: Hud0134CapsTracker::default(),
            amp_status2: AmpStatus2LayoutTracker::default(),
        }
    }

    /// Bitmask of unrecognized/fault VIP switch MsgIDs (`0x008b..=0x00bb`) already logged
    /// since startup (`bit = 1u64 << (msg_id - 0x008b)`).
    #[inline]
    pub const fn unmapped_switch_seen_mask(&self) -> u64 {
        self.switches.unmapped_seen_mask()
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() >= 64 {
            let _ = self.tx_queue.pop_front();
        }
        self.tx_queue.push_back(msg);
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn next_tx_frame(&mut self) -> Option<VipMessage> {
        self.tx_queue.pop_front()
    }

    fn handle_sys_hello(&mut self, out: &mut Vec<HwBusEvent>) {
        // Observe-only VBS/TAU handshake probes; actual TAU source select (0x01b4) and unmute
        // (0x0187) remain gated by `TauRouteGate::poll_route(now_ms, !stealth_dark && acc_on)`.
        // Never echo MSG_SYS_HELLO back or disturb active CameraPowerPolicy.
        self.enqueue(VipMessage::empty(MSG_SPI_COMM_READY));
        self.enqueue(VipMessage::ascii_bool(MSG_MIC_PWR_EN, true));
        self.enqueue(VipMessage::new(MSG_VBS_READY, &[0x01]));
        self.enqueue(VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x95, 0x01]));
        self.enqueue(VipMessage::new(MSG_AM_GET_LAST_MODE, &[0xff]));
        self.enqueue(VipMessage::new(MSG_AM_GET_VOL_MGR, &[0xff]));
        out.push(HwBusEvent::BusHello);
    }

    fn handle_hec_illumination(&mut self, p: &[u8], out: &mut Vec<HwBusEvent>) {
        // NEVER emit `HwBusEvent::ReverseRaw` from `0x0118[1]`: it leads `0x00C0[3]` by ~430 ms
        // and pulses during AT P<->D sweeps. Reverse is owned strictly by GPIO43 + `0x00C0[3]`.
        if let Some(hec) = HecIlluminationStatus::decode(p) {
            self.last_dimmer_level = hec.dimmer_pct;
            out.push(HwBusEvent::ParkingBrake(hec.parking_brake()));
            out.push(HwBusEvent::DimmerLevel(hec.dimmer_pct));
            out.push(HwBusEvent::Illumination {
                night_mode: hec.headlights_active() && !hec.dimmer_cancel(),
                dimmer_level: hec.dimmer_pct,
            });
            if let Some(ign) = decode_hec_ignition_ctrl(hec.ignition_ctrl_raw) {
                out.push(HwBusEvent::IgnitionChanged(ign));
                out.push(HwBusEvent::IgnitionCtrlRaw(hec.ignition_ctrl_raw));
            }
            out.push(HwBusEvent::ScbsOnOff(hec.scbs_enabled()));
            if p[6] <= 1 {
                out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                    hec_scbs_enabled_raw: Some(p[6]),
                    ..VehicleSettingsBusDelta::default()
                }));
            }
        }
    }

    #[must_use = "forward decoded VIP bus events into MzdCoreEngine::on_bus_events"]
    pub fn handle_rx(&mut self, msg: VipMessage, now_ms: u64) -> Vec<HwBusEvent> {
        let mut out = Vec::new();
        if let Some(mv) = self.atod_cal.decode_mv(&msg) {
            out.push(HwBusEvent::BatteryMv(mv));
        }

        let p = msg.payload_slice();
        match msg.msg_id {
            MSG_SYS_HELLO => self.handle_sys_hello(&mut out),
            MSG_HB_REQ => {
                self.enqueue(VipMessage::new(MSG_HB_RESP, &[]));
            }
            MSG_CAN_DAY_MODE => {
                if let Some(&b0) = p.first() {
                    let dimmer_level = p.get(1).copied().unwrap_or(self.last_dimmer_level);
                    out.push(HwBusEvent::Illumination {
                        night_mode: decode_can_day_mode(b0),
                        dimmer_level,
                    });
                }
            }
            MSG_HEC_ILLUMINATION_STATUS => self.handle_hec_illumination(p, &mut out),
            MSG_GCC_TELEMETRY => push_gcc_events(p, now_ms, &mut out),
            MSG_HEC_DISP_STATUS => self.hud_0134.observe(p, &mut out),
            MSG_AMP_STATUS_2 => self.amp_status2.observe(p, &mut out),
            MSG_VOLUME_ROTARY_CW => {
                self.switches
                    .handle_rotary(RotaryId::Volume, true, p, now_ms, &mut out);
            }
            MSG_VOLUME_ROTARY_CCW => {
                self.switches
                    .handle_rotary(RotaryId::Volume, false, p, now_ms, &mut out);
            }
            MSG_COMMANDER_ROTARY_CW => {
                self.switches
                    .handle_rotary(RotaryId::Commander, true, p, now_ms, &mut out);
            }
            MSG_COMMANDER_ROTARY_CCW => {
                self.switches
                    .handle_rotary(RotaryId::Commander, false, p, now_ms, &mut out);
            }
            MSG_ALL_BUTTONS_RELEASED => self.switches.release_all(now_ms, &mut out),
            0x008b..=0x00bb => {
                self.switches
                    .handle_switch(msg.msg_id, msg.len, p, now_ms, &mut out);
            }
            other => dispatch_stateless_rx(other, p, &mut out),
        }
        out
    }
}
