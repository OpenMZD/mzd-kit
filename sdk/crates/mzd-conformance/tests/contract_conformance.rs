// SPDX-License-Identifier: GPL-3.0-or-later
//! Executable `/run/mzd/*` Contract Conformance Suite (`mzd-kit#9`).
//!
//! Every shared scenario speaks strictly to the public `/run/mzd/*` endpoints
//! (`state.shm`, `input.sock`, `hal.sock`, `healthy`) via `mzd-protocol` clients and executes
//! identically against BOTH:
//! 1. **Real trace-driven `mzdd-core` (`MzdRuntimeServer` + `MzdCoreEngine`)** with
//!    `allow_sim_inject = false` driven by real 20-byte Mazda3 VIP SPI wire frames decoded via
//!    `mzd-hal-mazda-gen1::vip::{VipFrame, VipLinkState, VipMessage}` and GPIO43/GPIO106 edges.
//! 2. **`mzd-vm`'s unified virtual CMU (`SimServerHandle`)** driven by normalized `CmdSimInject`
//!    API stimuli.
//!
//! If either implementation drifts from `PROTOCOL_V1`, CI fails immediately.

mod conformance_suite;

use conformance_suite::backend_mzdd::RealMzddBackend;
use conformance_suite::backend_vm::MzdVmBackend;
use conformance_suite::{
    scenarios_core, scenarios_display_power, scenarios_hw_quirks, scenarios_layer1,
    scenarios_telemetry, scenarios_usb_boot, ConformanceBackend,
};

// `xtask/src/evidence.rs` verifies every `catalog.rs` `conformance_scenario` (`"fn scenario_..."`)
// verbatim against this file, so each macro invocation declares the real `fn scenario_*` entrypoint
// while dispatching directly to its cohesive domain module in `conformance_suite/`.
macro_rules! conformance_test {
    ($name:ident, fn $scenario:ident => $imp:path) => {
        fn $scenario(b: &mut dyn ConformanceBackend) {
            $imp(b);
        }

        mod $name {
            use super::*;

            #[test]
            fn against_real_mzdd_trace_driven() {
                let mut backend = RealMzddBackend::start();
                $scenario(&mut backend);
            }

            #[test]
            fn against_mzd_vm_virtual_cmu() {
                let mut backend = MzdVmBackend::start();
                $scenario(&mut backend);
            }
        }
    };
}

// Extended VIP CAN telemetry scenarios run against trace-driven `RealMzddBackend` so every field
// is proven end-to-end from real 20-byte Mazda3 VIP wire frames through `mzdd-core` to `/run/mzd/*`
// (`mzd-vm` shares the exact same `MzdCoreEngine` and tests `CmdSimInject` merge/reset directly).
macro_rules! conformance_test_mzdd_only {
    ($name:ident, fn $scenario:ident => $imp:path) => {
        fn $scenario(b: &mut dyn ConformanceBackend) {
            $imp(b);
        }

        mod $name {
            use super::*;

            #[test]
            fn against_real_mzdd_trace_driven() {
                let mut backend = RealMzddBackend::start();
                $scenario(&mut backend);
            }
        }
    };
}

conformance_test!(
    connect_burst_hello_capabilities_and_unknown_opcode,
    fn scenario_connect_burst_hello_capabilities_and_unknown_opcode
        => scenarios_core::scenario_connect_burst_hello_capabilities_and_unknown_opcode
);
conformance_test!(
    volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input,
    fn scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input
        => scenarios_core::scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input
);
conformance_test!(
    swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input,
    fn scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input
        => scenarios_core::scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input
);
conformance_test!(
    audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit,
    fn scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit
        => scenarios_core::scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit
);
conformance_test!(
    display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout,
    fn scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout
        => scenarios_display_power::scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout
);
conformance_test!(
    reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout,
    fn scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout
        => scenarios_display_power::scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout
);
conformance_test!(
    reverse_drm_opt_out_zero_interference_across_crash_and_re_enable,
    fn scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable
        => scenarios_display_power::scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable
);
conformance_test!(
    acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit,
    fn scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit
        => scenarios_display_power::scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit
);
conformance_test!(
    tuner_na_bounds_and_seek,
    fn scenario_tuner_na_bounds_and_seek => scenarios_core::scenario_tuner_na_bounds_and_seek
);
conformance_test!(
    bluetooth_pairing_coex_override_and_unicast_flight_recorder,
    fn scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder
        => scenarios_core::scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder
);
conformance_test!(
    time_observations_multi_source_replay_invalidation_and_1975_bounds,
    fn scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds
        => scenarios_core::scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds
);
conformance_test!(
    usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption,
    fn scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption
        => scenarios_usb_boot::scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption
);
conformance_test!(
    usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes,
    fn scenario_usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes
        => scenarios_usb_boot::scenario_usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes
);
conformance_test!(
    powertrain_telemetry_merge_replay_and_steering_angle,
    fn scenario_powertrain_telemetry_merge_replay_and_steering_angle
        => scenarios_telemetry::scenario_powertrain_telemetry_merge_replay_and_steering_angle
);
conformance_test_mzdd_only!(
    extended_keyless_body_safety_gating_and_latched_replay,
    fn scenario_extended_keyless_body_safety_gating_and_latched_replay
        => scenarios_telemetry::scenario_extended_keyless_body_safety_gating_and_latched_replay
);
conformance_test_mzdd_only!(
    extended_capabilities_parking_dynamics_gating_and_replay,
    fn scenario_extended_capabilities_parking_dynamics_gating_and_replay
        => scenarios_telemetry::scenario_extended_capabilities_parking_dynamics_gating_and_replay
);
conformance_test_mzdd_only!(
    extended_hud_status_and_vehicle_warnings_gating_and_replay,
    fn scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay
        => scenarios_telemetry::scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay
);
conformance_test!(
    enter_boot_menu_interlock_and_parked_handover,
    fn scenario_enter_boot_menu_interlock_and_parked_handover
        => scenarios_usb_boot::scenario_enter_boot_menu_interlock_and_parked_handover
);
conformance_test!(
    gnss_fix_event_nmea_tlvs_and_connect_replay,
    fn scenario_gnss_fix_event_nmea_tlvs_and_connect_replay
        => scenarios_telemetry::scenario_gnss_fix_event_nmea_tlvs_and_connect_replay
);

conformance_test!(
    display_power_mode_conformance,
    fn scenario_display_power_mode_conformance
        => scenarios_layer1::scenario_display_power_mode
);
conformance_test!(
    bt_pairing_edge_events_gating_conformance,
    fn scenario_bt_pairing_edge_events_gating_conformance
        => scenarios_layer1::scenario_bt_pairing_edge_events_gating
);

#[test]
fn mzdd_absorbs_mazda_hardware_quirks_below_api() {
    scenarios_hw_quirks::run_mzdd_absorbs_mazda_hardware_quirks_below_api();
}

#[test]
fn mzdd_display_power_mode_absorbs_crank_ride_through_and_prewake_stealth_dark() {
    scenarios_layer1::run_mzdd_crank_ride_through_and_prewake_stealth_dark();
}

#[test]
fn mzd_vm_door_lock_bounds_and_hud_brightness_normalization_conformance() {
    scenarios_layer1::run_vm_door_lock_bounds_and_hud_brightness();
}

#[test]
fn mzdd_dynamic_door_lock_trim_bounds_and_bcm_echo_guard_conformance() {
    scenarios_layer1::run_mzdd_dynamic_door_lock_trim_bounds_and_bcm_echo_guard();
}

#[test]
fn dual_backend_audio_output_ready_conformance() {
    scenarios_layer1::run_dual_backend_audio_output_ready();
}
