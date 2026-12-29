// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for Layer-1 `CmdSetCameraMode` interlocks, MT gear handling, and capture status updates.

use super::*;
use crate::bus::HwBusEvent;
use crate::power::{ACC_OFF_DEBOUNCE_MS, VIP_ALIVE_MAX_AGE_MS};
use crate::reverse::DualSourceReverse;
use mzd_protocol::{
    AckStatus, CameraMode, CameraModeAccess, CameraModeStatus, HalCommand, HalEvent, VehicleGear,
};
use std::path::PathBuf;
use std::sync::Arc;

fn persistent_camera_engine(allow_sim_inject: bool) -> MzdCoreEngine {
    let cfg = EngineConfig {
        allow_sim_inject,
        hw_prefs_path: Some(PathBuf::from("/tmp/mzd-test-unused-hw-prefs.cfg")),
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_camera_boot(CameraMode::Standard, CameraModeAccess::Persistent);
    eng
}

#[test]
fn set_camera_mode_enforces_speed_gear_and_mt_interlocks() {
    let mut eng = persistent_camera_engine(false);

    // 1. Fresh speed missing at startup -> blocked fail-closed.
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
        1_000,
    );
    assert_eq!(ack.status, AckStatus::BlockedByInterlock);
    assert!(out.persistence.camera_mode.is_none());

    // 2. Fresh speed = 0 in Park -> accepted & queued for async persistence.
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
        }],
        1_000,
    );
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
        1_050,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(!ack.persisted);
    assert_eq!(out.persistence.camera_mode, Some(CameraMode::Progressive));

    // 3. Stale speed (> VIP_ALIVE_MAX_AGE_MS) -> blocked fail-closed.
    let stale_ms = 1_000 + VIP_ALIVE_MAX_AGE_MS + 1;
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Auto,
        },
        stale_ms,
    );
    assert_eq!(ack.status, AckStatus::BlockedByInterlock);
    assert!(out.persistence.camera_mode.is_none());

    // 4. Moving (speed_kph_x10 > 0) -> blocked.
    let t = stale_ms + 100;
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 50,
            gear: VehicleGear::Neutral,
        }],
        t,
    );
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Auto,
        },
        t + 10,
    );
    assert_eq!(ack.status, AckStatus::BlockedByInterlock);
    assert!(out.persistence.camera_mode.is_none());

    // 5. Drive / Low / Reverse gears -> blocked even at 0 km/h.
    for blocked_gear in [VehicleGear::Drive, VehicleGear::Low, VehicleGear::Reverse] {
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: blocked_gear,
            }],
            t + 20,
        );
        let (ack, out) = eng.handle_command(
            HalCommand::SetCameraMode {
                mode: CameraMode::Auto,
            },
            t + 30,
        );
        assert_eq!(
            ack.status,
            AckStatus::BlockedByInterlock,
            "gear {blocked_gear:?} must be blocked"
        );
        assert!(out.persistence.camera_mode.is_none());
    }

    // 6. Manual-transmission cars: Neutral and Unknown at fresh speed == 0 -> accepted!
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Neutral,
        }],
        t + 40,
    );
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Auto,
        },
        t + 50,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(out.persistence.camera_mode, Some(CameraMode::Auto));

    eng.telem
        .sim_set_vehicle(0, 0, VehicleGear::Unknown, true, false);
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Unknown,
        }],
        t + 60,
    );
    assert_eq!(eng.telem.gear(), VehicleGear::Unknown);
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Standard,
        },
        t + 70,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(out.persistence.camera_mode, Some(CameraMode::Standard));
}

#[test]
fn set_camera_mode_enforces_reverse_and_power_interlocks() {
    let mut eng = persistent_camera_engine(false);
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
        }],
        1_000,
    );

    // Reverse engaged (GPIO/VIP dual-source) -> InhibitedByReverse takes top priority.
    eng.dual_rev.set_gpio(true);
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
        1_010,
    );
    assert_eq!(ack.status, AckStatus::InhibitedByReverse);
    assert!(out.persistence.camera_mode.is_none());
    eng.dual_rev.set_gpio(false);

    // ACC off / quiescing -> BlockedByInterlock.
    let _ = eng.on_bus_events(&[HwBusEvent::AccChanged(false)], 1_020);
    let _ = eng.tick(1_020 + ACC_OFF_DEBOUNCE_MS + 10);
    let (ack, out) = eng.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
        1_020 + ACC_OFF_DEBOUNCE_MS + 20,
    );
    assert_eq!(ack.status, AckStatus::BlockedByInterlock);
    assert!(out.persistence.camera_mode.is_none());

    // SafeShutdown seen on a fresh stationary engine -> BlockedByInterlock.
    let mut eng_sd = persistent_camera_engine(false);
    let _ = eng_sd.on_bus_events(
        &[
            HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: VehicleGear::Park,
            },
            HwBusEvent::SafeShutdown,
        ],
        2_000,
    );
    let (ack, out) = eng_sd.handle_command(
        HalCommand::SetCameraMode {
            mode: CameraMode::Progressive,
        },
        2_010,
    );
    assert_eq!(ack.status, AckStatus::BlockedByInterlock);
    assert!(out.persistence.camera_mode.is_none());
}

#[test]
fn set_camera_mode_enforces_hardware_live_usb_and_access_policies() {
    let base_cmd = HalCommand::SetCameraMode {
        mode: CameraMode::Progressive,
    };

    // No backup camera -> DisabledByPolicy.
    let mut cfg = EngineConfig {
        allow_sim_inject: true,
        hw_prefs_path: Some(PathBuf::from("/tmp/mzd-test-unused-hw-prefs.cfg")),
        ..EngineConfig::default()
    };
    cfg.hw.has_backup_camera = false;
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_camera_boot(CameraMode::Standard, CameraModeAccess::Persistent);
    let (ack, out) = eng.handle_command(base_cmd.clone(), 100);
    assert_eq!(ack.status, AckStatus::DisabledByPolicy);
    assert!(out.persistence.camera_mode.is_none());

    // Live-USB boot -> DisabledByPolicy.
    let mut cfg = EngineConfig {
        allow_sim_inject: true,
        hw_prefs_path: Some(PathBuf::from("/tmp/mzd-test-unused-hw-prefs.cfg")),
        ..EngineConfig::default()
    };
    cfg.boot.live_usb = true;
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_camera_boot(CameraMode::Standard, CameraModeAccess::Persistent);
    let (ack, out) = eng.handle_command(base_cmd.clone(), 100);
    assert_eq!(ack.status, AckStatus::DisabledByPolicy);
    assert!(out.persistence.camera_mode.is_none());

    // Missing hw_prefs_path -> DisabledByPolicy.
    let cfg = EngineConfig {
        allow_sim_inject: true,
        hw_prefs_path: None,
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    eng.set_camera_boot(CameraMode::Standard, CameraModeAccess::Persistent);
    let (ack, out) = eng.handle_command(base_cmd.clone(), 100);
    assert_eq!(ack.status, AckStatus::DisabledByPolicy);
    assert!(out.persistence.camera_mode.is_none());

    // Non-Persistent access modes (Override, Volatile) -> DisabledByPolicy.
    for access in [CameraModeAccess::Override, CameraModeAccess::Volatile] {
        let mut eng = persistent_camera_engine(true);
        eng.set_camera_boot(CameraMode::Standard, access);
        let (ack, out) = eng.handle_command(base_cmd.clone(), 100);
        assert_eq!(
            ack.status,
            AckStatus::DisabledByPolicy,
            "access {access:?} must be rejected"
        );
        assert!(out.persistence.camera_mode.is_none());
    }
}

#[test]
fn update_camera_capture_deduplicates_and_ignores_auto() {
    let mut eng = persistent_camera_engine(true);
    let mut out = EngineStepOutput::default();

    // Auto is never a valid negotiated actual mode -> ignored.
    eng.update_camera_capture(Some(CameraMode::Auto), &mut out);
    assert!(out.hal_events.is_empty());
    assert_eq!(eng.camera_mode_status().actual, None);

    // Valid negotiated mode emits EvtCameraMode once and deduplicates repeats.
    eng.update_camera_capture(Some(CameraMode::Progressive), &mut out);
    assert_eq!(
        out.hal_events,
        vec![HalEvent::CameraMode(CameraModeStatus {
            boot: CameraMode::Standard,
            next: CameraMode::Standard,
            actual: Some(CameraMode::Progressive),
            access: CameraModeAccess::Persistent,
        })]
    );
    out.hal_events.clear();
    eng.update_camera_capture(Some(CameraMode::Progressive), &mut out);
    assert!(out.hal_events.is_empty());
}
