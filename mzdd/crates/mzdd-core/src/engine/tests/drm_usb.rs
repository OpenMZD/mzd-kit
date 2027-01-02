// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::{HwBusCommand, HwBusEvent};
use crate::reverse::DualSourceReverse;
use mzd_protocol::*;
use std::sync::Arc;

#[test]
fn real_hardware_engine_rejects_sim_inject_fail_closed() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let (ack, out) = eng.handle_command(
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        }),
        100,
    );
    assert_eq!(ack.status, AckStatus::Unsupported);
    assert!(out.hal_events.is_empty());
    assert!(!eng.snapshot(100).is_reverse());
}

#[cfg(feature = "sim")]
#[test]
fn crash_proof_drm_failover_activates_on_guest_disconnect_in_reverse_and_yields_on_claim() {
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: true,
        ..Default::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);

    let _ = eng.on_guest_count_changed(1, 100);
    let _ = eng.handle_command(HalCommand::GuestHeartbeat { seq: 1 }, 100);
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
        200,
    );
    assert!(eng.snapshot(200).is_reverse());
    assert!(!eng.snapshot(200).is_drm_failover());

    let out = eng.on_guest_count_changed(0, 250);
    assert_eq!(out.drm_failover_changed, Some(true));
    assert!(eng.snapshot(250).is_drm_failover());

    let _ = eng.on_guest_count_changed(1, 400);
    let (ack, claim_out) = eng.handle_command(HalCommand::ClaimDrmMaster, 405);
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(claim_out.drm_failover_changed, Some(false));
    assert!(!eng.snapshot(405).is_drm_failover());
}

#[test]
fn vip_alive_and_battery_mv_clear_stale_vip_and_low_battery_interlocks() {
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: false,
        stock_backup_verified: true,
        ..Default::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);

    // Before any VIP frame arrives, Lifecycle must fail-closed with StaleVip.
    assert!(matches!(
        eng.lifecycle_event(100),
        HalEvent::Lifecycle {
            can_reboot_stock: false,
            interlock_block: InterlockBlock::StaleVip,
            ..
        }
    ));

    // First VIP ACK clears StaleVip immediately and transitions flash block to LowBattery.
    let out_alive = eng.on_bus_alive(200);
    assert!(out_alive.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Lifecycle {
            can_reboot_stock: true,
            can_uninstall: false,
            interlock_block: InterlockBlock::LowBattery,
            ..
        }
    )));

    // Valid ATOD battery voltage clears LowBattery and updates state.shm.battery_mv.
    let out_bat = eng.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 250);
    assert_eq!(eng.snapshot(250).battery_mv, 13_796);
    assert!(out_bat.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Lifecycle {
            can_reboot_stock: true,
            can_uninstall: true,
            interlock_block: InterlockBlock::None,
            ..
        }
    )));

    // When BatteryMv arrives as the very first VIP event on a stale engine, emit ONE
    // deduplicated HalEvent::Lifecycle (InterlockBlock::None) — never a stale LowBattery first!
    let mut fresh = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            stock_backup_verified: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let first_bat = fresh.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 300);
    let lc_events: Vec<&HalEvent> = first_bat
        .hal_events
        .iter()
        .filter(|e| matches!(e, HalEvent::Lifecycle { .. }))
        .collect();
    assert_eq!(lc_events.len(), 1);
    assert!(matches!(
        lc_events[0],
        HalEvent::Lifecycle {
            can_reboot_stock: true,
            can_uninstall: true,
            interlock_block: InterlockBlock::None,
            ..
        }
    ));
}

#[test]
fn lvds_pwm_stays_dark_until_guest_ready_or_drm_failover_and_requests_post_drm_wake() {
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: true,
        ..Default::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);

    // Before CmdGuestReady (and !drm_failover): LVDS stays dark (0) even though backlight
    // target is non-zero -> prevents pre-Frame-0 flash and premature Display MCU wake!
    assert!(eng.desired_backlight_pwm() > 0);
    assert!(!eng.is_display_modeset_ready());
    assert_eq!(eng.effective_lvds_pwm(), 0);

    // Brightness commands before GuestReady update backlight policy but keep LVDS dark (0).
    let (ack_b, b_out) = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 50);
    assert_eq!(ack_b.status, AckStatus::Ok);
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert_eq!(b_out.desired_pwm, Some(0));

    // On CmdGuestReady (after Guest drmModeSetCrtc + Frame 0 flip), LVDS unlocks to target PWM
    // and explicitly requests post-DRM cold wake!
    let (ack_r, ready_out) = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 100);
    assert_eq!(ack_r.status, AckStatus::Ok);
    assert!(eng.is_display_modeset_ready());
    assert!(ready_out.lvds_wake_requested);
    assert_eq!(ready_out.healthy_file_state, Some(true));
    assert!(eng.snapshot(100).is_guest_ready());
    let target_pwm = eng.desired_backlight_pwm();
    assert!(target_pwm > 0);
    assert_eq!(eng.effective_lvds_pwm(), target_pwm);
    assert_eq!(ready_out.desired_pwm, Some(target_pwm));

    // Cold-boot Reverse failover with no Guest ALSO unlocks LVDS PWM for FMVSS 111!
    let mut cold_rev = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_eq!(cold_rev.effective_lvds_pwm(), 0);
    let rev_out = cold_rev.on_gpio43_edge(true, 10);
    assert_eq!(rev_out.drm_failover_changed, Some(true));
    assert!(cold_rev.is_display_modeset_ready());
    assert!(cold_rev.effective_lvds_pwm() > 0);
    assert_eq!(rev_out.desired_pwm, Some(cold_rev.effective_lvds_pwm()));
}

#[test]
fn fork_b_radio_coex_single_writer_and_unconditional_bt_pairing_override() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    assert!(!eng.effective_wifi_priority());

    // Guest requests Wi-Fi priority -> bt_coex_state = 0
    let (ack1, out1) = eng.handle_command(
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        100,
    );
    assert_eq!(ack1.status, AckStatus::Ok);
    assert_eq!(out1.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());

    // BtStartPairing unconditionally overrides coex back to bt_coex_state = 1!
    let (ack2, out2) = eng.handle_command(HalCommand::BtStartPairing, 200);
    assert_eq!(ack2.status, AckStatus::Ok);
    assert_eq!(out2.radio_coex_wifi_priority, Some(false));
    assert!(!eng.effective_wifi_priority());
    assert!(eng.snapshot(200).is_bt_pairing_active());

    // Even if Guest re-requests wifi_priority=true during pairing, override holds!
    let (ack3, out3) = eng.handle_command(
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        300,
    );
    assert_eq!(ack3.status, AckStatus::Ok);
    assert_eq!(out3.radio_coex_wifi_priority, None);
    assert!(!eng.effective_wifi_priority());

    // Cancelling pairing cleanly restores requested wifi_priority=true!
    let (ack4, out4) = eng.handle_command(HalCommand::BtCancelPairing, 400);
    assert_eq!(ack4.status, AckStatus::Ok);
    assert_eq!(out4.radio_coex_wifi_priority, Some(true));
    assert!(eng.effective_wifi_priority());
    assert!(!eng.snapshot(400).is_bt_pairing_active());
}

#[test]
fn fork_c_cap_reverse_render_zero_cooperative_yield_and_150ms_eviction() {
    // A. Cooperative CAP_REVERSE_RENDER=0 Guest yields DRM master in < 5 ms and recovers on exit
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let _ = eng.on_guest_count_changed(1, 50);
    let peer_pid = unsafe { libc::getpid() } + 10_000;
    let (ack, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(peer_pid), 1, 100);
    assert_eq!(ack.status, AckStatus::Ok);

    // Engage Reverse -> emits EvtYieldDrmMaster(Reverse, 150ms), does NOT evict immediately
    let out_rev = eng.on_gpio43_edge(true, 1_000);
    assert!(out_rev.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms: 150
        }
    )));
    assert_eq!(out_rev.evict_guest_pid, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // Guest confirms CmdDrmYielded at +4 ms -> ReverseCamera failover arms cleanly!
    let (yack, yout) =
        eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer_pid), 1, 1_004);
    assert_eq!(yack.status, AckStatus::Ok);
    assert_eq!(yout.evict_guest_pid, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    assert!(eng.snapshot(1_004).is_drm_failover());

    // Reverse exits -> drm_failover disarms so Guest regains DRM master!
    let out_exit = eng.on_gpio43_edge(false, 4_000);
    assert_eq!(out_exit.drm_failover_changed, Some(false));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // B. Unresponsive CAP_REVERSE_RENDER=0 Guest evicted via SO_PEERCRED at 150 ms
    let rev2 = Arc::new(DualSourceReverse::new());
    let mut eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
    let _ = eng2.on_guest_count_changed(1, 50);
    let _ =
        eng2.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(peer_pid), 1, 100);
    let _ = eng2.on_gpio43_edge(true, 1_000);
    assert_eq!(eng2.tick(1_149).evict_guest_pid, None);
    let evict = eng2.tick(1_150);
    assert_eq!(evict.evict_guest_pid, Some(peer_pid));
    assert_eq!(evict.healthy_file_state, Some(false));
    assert_eq!(eng2.drm_failover_mode(), DrmFailoverMode::ReverseCamera);

    // C. Safety guard: PID <= 1 and own PID are NEVER populated in evict_guest_pid!
    let own_pid = unsafe { libc::getpid() };
    for unsafe_pid in [1, own_pid] {
        let mut safe_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = safe_eng.on_guest_count_changed(1, 10);
        let _ = safe_eng.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(unsafe_pid),
            1,
            20,
        );
        let _ = safe_eng.on_gpio43_edge(true, 100);
        let t = safe_eng.tick(260);
        assert_eq!(t.evict_guest_pid, None);
        assert_eq!(safe_eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }
}

#[test]
fn cap_reverse_render_one_gives_true_zero_interference_across_crash_until_re_enabled() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let peer1 = unsafe { libc::getpid() } + 20_001;
    let peer2 = peer1 + 1;

    let _ = eng.on_guest_count_changed(1, 50);
    let _ = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(peer1),
        1,
        100,
    );
    assert!(eng.is_reverse_render_opt_out());

    // 1. Reverse engages -> NO EvtYieldDrmMaster, NO watchdog eviction, NO DRM failover!
    let out_rev = eng.on_gpio43_edge(true, 1_000);
    assert!(!out_rev
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::YieldDrmMaster { .. })));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert_eq!(eng.tick(10_000).evict_guest_pid, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // 2. Guest crashes/disconnects during Reverse -> clears healthy & guest_ready,
    //    but stays TRUE ZERO-INTERFERENCE (`drm_failover_mode == Off`, never claims DRM!).
    let crash = eng.on_peer_disconnected(1, true, false, 0, 12_000);
    assert_eq!(crash.healthy_file_state, Some(false));
    assert!(!eng.is_guest_ready());
    assert!(eng.is_reverse_render_opt_out());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert!(!eng.snapshot(12_000).is_drm_failover());
    assert_eq!(eng.tick(20_000).evict_guest_pid, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // Even toggling Reverse off -> on while 0 Guests are connected keeps zero interference!
    let _ = eng.on_gpio43_edge(false, 21_000);
    let _ = eng.on_gpio43_edge(true, 22_000);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // 3. Respawned Guest reconnects with CAP_REVERSE_RENDER=1 -> still zero interference!
    let _ = eng.on_guest_count_changed(1, 23_000);
    let (_, ready_out) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(peer2),
        2,
        23_500,
    );
    assert_eq!(ready_out.healthy_file_state, Some(true));
    assert_eq!(eng.tick(30_000).evict_guest_pid, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // 4. Explicit `CmdGuestReady { caps: 0 }` clears opt-out and immediately re-enables
    //    safe-by-default cooperative DRM yield (`EvtYieldDrmMaster`, 150 ms)!
    let (_, reenable_out) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(peer2), 2, 31_000);
    assert!(!eng.is_reverse_render_opt_out());
    assert!(reenable_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms: 150
        }
    )));
    let (_, y_out) = eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 2, 31_010);
    assert_eq!(
        y_out.drm_failover_mode,
        Some(DrmFailoverMode::ReverseCamera)
    );
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
}

#[test]
fn gpio43_reverse_release_logs_source_gpio_in_flight_recorder_and_hal_event() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

    let enter = eng.on_gpio43_edge(true, 1_000);
    assert!(enter.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Reverse {
            engaged: true,
            source: ReverseSource::Gpio
        }
    )));

    let exit = eng.on_gpio43_edge(false, 2_000);
    assert!(exit.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Reverse {
            engaged: false,
            source: ReverseSource::Gpio
        }
    )));

    let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 2_001);
    let log: String = dump
        .unicast_events
        .into_iter()
        .filter_map(|e| match e {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        log.contains("[reverse] engaged=true source=Gpio"),
        "flight log:\n{log}"
    );
    assert!(
        log.contains("[reverse] engaged=false source=Gpio"),
        "GPIO43 release must log source=Gpio (not source=Sim):\n{log}"
    );
    assert!(
        !log.contains("engaged=false source=Sim"),
        "flight log:\n{log}"
    );
}

#[test]
fn non_primary_peer_cannot_forge_drm_yield_or_heartbeat() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let peer1 = unsafe { libc::getpid() } + 10_200;
    let peer2 = peer1 + 1;

    let _ = eng.on_guest_count_changed(2, 50);
    let (ack_ready, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(peer1), 1, 100);
    assert_eq!(ack_ready.status, AckStatus::Ok);
    let (hb1, _) =
        eng.handle_command_from_peer(HalCommand::GuestHeartbeat { seq: 1 }, Some(peer1), 1, 150);
    assert_eq!(hb1.status, AckStatus::Ok);

    // Engage Reverse -> emits EvtYieldDrmMaster(150ms) for caps=0 Guest
    let _ = eng.on_gpio43_edge(true, 1_000);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // Second client (client_id=2, peer_pid=peer2) MUST NOT be able to forge DrmYielded or GuestHeartbeat!
    let (yield_spoof, yield_out) =
        eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 2, 1_050);
    assert_eq!(yield_spoof.status, AckStatus::BadRequest);
    assert_eq!(yield_out.drm_failover_mode, None);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // Even matching client_id with a different SO_PEERCRED PID MUST fail closed!
    let (pid_spoof, _) =
        eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 1, 1_070);
    assert_eq!(pid_spoof.status, AckStatus::BadRequest);

    let (hb_spoof, _) = eng.handle_command_from_peer(
        HalCommand::GuestHeartbeat { seq: 99 },
        Some(peer2),
        2,
        1_100,
    );
    assert_eq!(hb_spoof.status, AckStatus::BadRequest);

    // Because every spoofed DrmYielded was rejected, unresponsive primary Guest peer1 MUST
    // still be evicted on exact 150 ms cooperative yield deadline (t = 1_150)!
    let evict = eng.tick(1_150);
    assert_eq!(evict.evict_guest_pid, Some(peer1));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
}

#[test]
fn crash_loop_recovery_banner_arms_after_three_unready_crashes_and_yields_to_reverse_and_ready() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

    // 2 crashes without CmdGuestReady -> still Off
    for cid in 1..=2u64 {
        let _ = eng.on_guest_count_changed(1, cid * 100);
        let out = eng.on_peer_disconnected(cid, true, false, 0, cid * 100 + 20);
        assert_eq!(out.drm_failover_mode, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    }

    // 3rd crash without CmdGuestReady -> CrashLoopBanner(3) arms + unlocks LVDS PWM!
    let _ = eng.on_guest_count_changed(1, 300);
    let out3 = eng.on_peer_disconnected(3, false, false, 0, 320);
    assert_eq!(
        out3.drm_failover_mode,
        Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
    );
    assert!(eng.snapshot(320).is_crash_recovery());
    assert!(eng.snapshot(320).is_drm_failover());
    assert!(eng.effective_lvds_pwm() > 0);

    // Shifting into Reverse immediately upgrades CrashLoopBanner -> ReverseCamera!
    let out_rev = eng.on_gpio43_edge(true, 400);
    assert_eq!(
        out_rev.drm_failover_mode,
        Some(DrmFailoverMode::ReverseCamera)
    );
    let out_exit = eng.on_gpio43_edge(false, 500);
    assert_eq!(
        out_exit.drm_failover_mode,
        Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
    );

    // Recovered Guest sends CmdGuestReady -> clears CrashLoopBanner and resets crash counter!
    let _ = eng.on_guest_count_changed(1, 600);
    let (_, ready_out) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, None, 4, 620);
    assert_eq!(ready_out.drm_failover_mode, Some(DrmFailoverMode::Off));
    assert!(!eng.snapshot(620).is_crash_recovery());
}

#[test]
fn night_trim_step_stock_curve_and_hw_prefs_persistence_hydrate_on_reboot() {
    let dir = std::env::temp_dir().join(format!("mzd-eng-prefs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prefs_path = dir.join("hw-prefs.cfg");

    let cfg = EngineConfig {
        hw_prefs_path: Some(prefs_path.clone()),
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg.clone(), Arc::new(DualSourceReverse::new()));
    let _ = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 10);

    // Set Day brightness = 80%, then switch to Night mode and set NightTrimStep = -5 (exact 10 PWM)
    let _ = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 20);
    assert_eq!(eng.backlight.day_percent(), 80);

    let (ack_nt, out_nt) = eng.handle_command(HalCommand::SetNightTrimStep { step: -5 }, 30);
    assert_eq!(ack_nt.status, AckStatus::Ok);
    assert!(out_nt.persistence.hw_prefs);
    // Day brightness must stay untouched!
    assert_eq!(eng.backlight.day_percent(), 80);

    let _ = eng.handle_command(
        HalCommand::SetNightMode {
            mode: mzd_protocol::NightModePolicy::Night,
        },
        40,
    );
    // Stock 74.00.324A Night step -5 == exact 10 PWM (lowest flicker-free LED duty, NOT 0 off!)
    assert_eq!(
        eng.effective_lvds_pwm(),
        crate::backlight::STOCK_NIGHT_CURVE[0]
    );
    assert_eq!(eng.effective_lvds_pwm(), 10);

    // Out-of-range night trim step rejected fail-closed!
    let (bad_ack, _) = eng.handle_command(HalCommand::SetNightTrimStep { step: -6 }, 50);
    assert_eq!(bad_ack.status, AckStatus::InvalidValue);

    let _ = eng.handle_command(
        HalCommand::SetVolume {
            level: 33,
            stream: Some(AudioStream::Media),
        },
        60,
    );
    eng.export_hw_prefs()
        .save_file_atomic(&prefs_path)
        .expect("save prefs");

    // Fresh engine cold boot hydrates persisted night mode, night trim, day %, & volume!
    let eng2 = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    assert_eq!(eng2.backlight.day_percent(), 80);
    assert_eq!(eng2.backlight.night_trim_step(), Some(-5));
    assert!(eng2.backlight.effective_night_mode());
    assert_eq!(eng2.audio.media_volume(), 33);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usb_bundle_default_guest_cooperative_prompt_keys_and_reverse_preemption() {
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: true,
        stock_backup_verified: true,
        ..Default::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);
    let _ = eng.on_guest_count_changed(1, 100);
    let (ack, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 100);
    assert_eq!(ack.status, AckStatus::Ok);

    // Insert verified USB OS bundle -> EvtUsbBundleReady + EvtYieldDrmMaster(BootPrompt, 500ms).
    let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
    assert!(out.hal_events.iter().any(
        |e| matches!(e, HalEvent::UsbBundleReady(b) if b.present && b.name == "Greenlight OS 0.4.0")
    ));
    assert!(out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            deadline_ms: 500
        }
    )));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert!(eng.next_poll_timeout_ms(210) <= 20);

    // Cooperative Guest sends CmdDrmYielded -> BootPrompt activates immediately.
    let (ack, y_out) = eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 250);
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(y_out.drm_failover_mode, Some(DrmFailoverMode::BootPrompt));
    assert!(eng.snapshot(250).is_drm_failover());

    // Commander input is forwarded as exact 1-byte ASCII tokens and NOT leaked to input.sock;
    // Volume knob continues operating below the API!
    let mut key_out = EngineStepOutput::default();
    eng.process_input(
        MzdInputEvent::rotary(260, RotaryId::Commander, 2, 1),
        260,
        &mut key_out,
    );
    eng.process_input(
        MzdInputEvent::button(265, CarKey::CommanderPush, true, 2),
        265,
        &mut key_out,
    );
    eng.process_input(
        MzdInputEvent::button(270, CarKey::CommanderPush, false, 3),
        270,
        &mut key_out,
    );
    eng.process_input(
        MzdInputEvent::button(275, CarKey::Back, true, 4),
        275,
        &mut key_out,
    );
    assert_eq!(key_out.boot_prompt_keys, b"++pob");
    assert!(
        key_out.input_events.is_empty(),
        "BootPrompt must not leak Commander keys to hidden Guest"
    );

    let mut vol_out = EngineStepOutput::default();
    eng.process_input(
        MzdInputEvent::rotary(280, RotaryId::Volume, 1, 5),
        280,
        &mut vol_out,
    );
    assert!(vol_out.boot_prompt_keys.is_empty());
    assert!(vol_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::VolumeUi(_))));

    // Reverse engages during BootPrompt -> instant 0 ms transition BootPrompt -> ReverseCamera!
    let rev_out = eng.on_gpio43_edge(true, 300);
    assert_eq!(
        rev_out.drm_failover_mode,
        Some(DrmFailoverMode::ReverseCamera)
    );
    assert!(rev_out.evict_guest_pid.is_none());

    // Exiting Reverse returns cleanly to Off without re-popping the preempted bundle!
    let exit_out = eng.on_gpio43_edge(false, 400);
    assert_eq!(exit_out.drm_failover_mode, Some(DrmFailoverMode::Off));
    assert!(!eng.snapshot(400).is_drm_failover());
}

#[test]
fn usb_bundle_uncooperative_guest_timeout_is_strictly_non_lethal() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let _ = eng.on_guest_count_changed(1, 100);
    let _ = eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(7777), 1, 100);

    let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
    assert!(out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            deadline_ms: 500
        }
    )));

    // Guest ignores EvtYieldDrmMaster(BootPrompt) well past 500 ms -> NEVER SIGKILL, NEVER clear healthy!
    let t_out = eng.tick(750);
    assert!(
        t_out.evict_guest_pid.is_none(),
        "BootPrompt timeout MUST NEVER kill Guest"
    );
    assert!(
        t_out.healthy_file_state.is_none(),
        "BootPrompt timeout MUST NEVER remove /run/mzd/healthy"
    );
    assert!(eng.is_guest_ready());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert!(!eng.snapshot(750).is_drm_failover());

    // Subsequent ticks do NOT spam EvtYieldDrmMaster again for the same insertion.
    let t_out2 = eng.tick(1_500);
    assert!(t_out2
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::YieldDrmMaster { .. })));
}

#[cfg(feature = "sim")]
#[test]
fn guest_cap_boot_ui_zero_interference_and_usb_update_modes() {
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        allow_sim_inject: true,
        stock_backup_verified: false, // No internal backup -> Try allowed, Install blocked!
        ..Default::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);
    let _ = eng.on_guest_count_changed(1, 100);
    let _ = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_BOOT_UI,
        },
        Some(8888),
        1,
        100,
    );
    assert!(eng.is_boot_ui_opt_out());

    // Before bundle inserted -> CmdUsbUpdate rejects with BadRequest.
    let (no_bundle_ack, _) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        150,
    );
    assert_eq!(no_bundle_ack.status, AckStatus::BadRequest);

    // Insert bundle -> EvtUsbBundleReady delivered with ZERO EvtYieldDrmMaster and ZERO DRM failover!
    let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
    assert!(out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::UsbBundleReady(b) if b.present)));
    assert!(out
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::YieldDrmMaster { .. })));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    // Try mode works even without stock_backup_verified or 11.0V flash gate!
    let (try_ack, try_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        250,
    );
    assert_eq!(try_ack.status, AckStatus::Ok);
    assert_eq!(
        match try_out.lifecycle_request {
            Some(LifecycleRequest::UsbUpdate(ref r)) => Some(r.mode),
            _ => None,
        },
        Some(UsbUpdateMode::Try)
    );

    // Install mode requires full flash interlock (11.0V + verified stock backup).
    let (inst_blk, inst_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        260,
    );
    assert_eq!(inst_blk.status, AckStatus::BlockedByInterlock);
    assert!(!matches!(
        inst_out.lifecycle_request,
        Some(LifecycleRequest::UsbUpdate(_))
    ));

    eng.set_stock_backup_verified(true);
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
        270,
    );
    let (inst_ok, inst_ok_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        280,
    );
    assert_eq!(inst_ok.status, AckStatus::Ok);
    assert_eq!(
        match inst_ok_out.lifecycle_request {
            Some(LifecycleRequest::UsbUpdate(ref r)) => Some(r.mode),
            _ => None,
        },
        Some(UsbUpdateMode::Install)
    );
}

#[test]
fn early_boot_back_triggers_menu_once_and_retired_back_nav_never_reboots() {
    // 1. Cooperative Guest ready before 4 s: Back held 1.2 s emits EvtYieldDrmMaster(Recovery, 150 ms),
    //    waits for CmdDrmYielded, sets DRM_FAILOVER=1 + request_boot_menu, and restores cleanly on finish.
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng.on_guest_count_changed(1, 100);
    let _ = eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 1_500);
    let mut out = EngineStepOutput::default();
    eng.process_input(
        MzdInputEvent::button(2_000, CarKey::Back, true, 1),
        2_000,
        &mut out,
    );
    assert!(
        !matches!(out.lifecycle_request, Some(LifecycleRequest::BootMenu)),
        "brief press must not trigger immediately"
    );
    assert!(!matches!(
        eng.tick(3_199).lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    let hold_out = eng.tick(3_200);
    assert!(
        !matches!(hold_out.lifecycle_request, Some(LifecycleRequest::BootMenu)),
        "must yield Guest DRM before launching menu"
    );
    assert!(eng.is_boot_menu_yield_pending());
    assert!(hold_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Recovery,
            deadline_ms: 150,
        }
    )));
    let (ack, yield_out) =
        eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 3_240);
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(matches!(
        yield_out.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    assert!(eng.is_drm_failover_active());
    assert!(eng.is_guest_ready(), "cooperative Guest stays alive");
    let done_out = eng.finish_boot_menu_handover(3_500);
    assert!(!eng.is_drm_failover_active());
    assert_eq!(done_out.drm_failover_changed, Some(false));
    assert!(
        !matches!(
            eng.tick(3_800).lifecycle_request,
            Some(LifecycleRequest::BootMenu)
        ),
        "must fire at most once"
    );

    // 2. Frozen/uncooperative Guest ignoring EvtYieldDrmMaster(Recovery) past 150 ms is evicted
    //    so mzd-boot menu gets DRM master even when the Guest hangs!
}

#[test]
fn early_boot_back_evicts_uncooperative_guest_and_retired_back_nav_never_reboots() {
    let mut eng_frozen =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng_frozen.on_guest_count_changed(1, 100);
    let _ =
        eng_frozen.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(9876), 1, 500);
    let mut f_out = EngineStepOutput::default();
    eng_frozen.process_input(
        MzdInputEvent::button(1_000, CarKey::Back, true, 1),
        1_000,
        &mut f_out,
    );
    let armed = eng_frozen.tick(2_200);
    assert!(!matches!(
        armed.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    assert!(eng_frozen.is_boot_menu_yield_pending());
    let evicted = eng_frozen.tick(2_350);
    assert!(matches!(
        evicted.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    assert_eq!(evicted.evict_guest_pid, Some(9876));
    assert_eq!(evicted.healthy_file_state, Some(false));
    assert!(!eng_frozen.is_guest_ready());
    assert!(eng_frozen.is_drm_failover_active());

    // 3. Zero Guests connected: Back held 1.2 s triggers mzd-boot menu immediately without yield wait.
    let mut eng_empty =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let mut e_out = EngineStepOutput::default();
    eng_empty.process_input(
        MzdInputEvent::button(500, CarKey::Back, true, 1),
        500,
        &mut e_out,
    );
    let empty_fire = eng_empty.tick(1_700);
    assert!(matches!(
        empty_fire.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    assert!(eng_empty.is_drm_failover_active());

    // 4. After the 4 s early-boot window expires, holding Back + Nav for 6+ seconds MUST NOT
    //    trigger either RebootStock or boot menu!
    let mut eng2 = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: true,
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng2.handle_command(HalCommand::GuestReady { caps: 0 }, 100);
    let _ = eng2.tick(4_500); // window expired with 0 ms overhead
    let mut inp_out = EngineStepOutput::default();
    eng2.process_input(
        MzdInputEvent::button(5_000, CarKey::Back, true, 1),
        5_000,
        &mut inp_out,
    );
    eng2.process_input(
        MzdInputEvent::button(5_010, CarKey::Nav, true, 2),
        5_010,
        &mut inp_out,
    );
    assert!(!matches!(
        inp_out.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    let tick_out = eng2.tick(12_000);
    assert!(!matches!(
        tick_out.lifecycle_request,
        Some(LifecycleRequest::RebootStock)
    ));
    assert!(!matches!(
        tick_out.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
}

#[cfg(feature = "sim")]
#[test]
fn live_usb_flag_suppresses_usb_bundle_detection_and_enables_reboot_stock() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: false,
            boot: BootLifecycleConfig {
                can_reboot_stock: true,
                live_usb: true,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    // 1. LIVE_USB bit (1 << 21) is exposed in state.shm snapshot.
    let snap = eng.snapshot(100);
    assert!(snap.is_live_usb());
    assert_ne!(snap.flags & MzdFlags::LIVE_USB, 0);

    // 2. USB bundle insertions are completely suppressed in Live-USB Try mode
    //    (zero EvtUsbBundleReady, zero hosted usb-prompt, usb_update_ready=false).
    let usb_out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
    assert!(usb_out.hal_events.is_empty());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert!(eng.current_usb_bundle().is_none());
    assert!(matches!(
        eng.lifecycle_event(200),
        HalEvent::Lifecycle {
            can_reboot_stock: true,
            can_uninstall: false,
            usb_update_ready: false,
            ..
        }
    ));

    // 3. RebootStock succeeds in Live-USB Try mode even without stock_backup_verified!
    let (ack_ok, out_ok) = eng.handle_command(HalCommand::RebootStock, 250);
    assert_eq!(ack_ok.status, AckStatus::Ok);
    assert!(matches!(
        out_ok.lifecycle_request,
        Some(LifecycleRequest::RebootStock)
    ));

    // 4. RebootStock fails closed with explicit Unsupported (never silent Ok!) when no
    //    stock reboot path is configured (not live_usb, no Path A p3, no stock backup).
    let mut no_stock = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: false,
            boot: BootLifecycleConfig {
                can_reboot_stock: false,
                live_usb: false,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(!no_stock.snapshot(100).is_live_usb());
    assert!(matches!(
        no_stock.lifecycle_event(100),
        HalEvent::Lifecycle {
            can_reboot_stock: false,
            ..
        }
    ));
    let (ack_unsup, out_unsup) = no_stock.handle_command(HalCommand::RebootStock, 150);
    assert_eq!(ack_unsup.status, AckStatus::Unsupported);
    assert!(ack_unsup.detail.contains("stock reboot unavailable"));
    assert!(!matches!(
        out_unsup.lifecycle_request,
        Some(LifecycleRequest::RebootStock)
    ));
}

#[test]
fn enter_boot_menu_enforces_availability_interlocks_and_drm_handover() {
    // 1. Fail closed with Unsupported when neither Path A boot-state, stock backup, nor live_usb exists.
    let mut eng_unavail =
        MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let _ = eng_unavail.on_bus_alive(100);
    let (ack_unavail, out_unavail) = eng_unavail.handle_command(HalCommand::EnterBootMenu, 200);
    assert_eq!(ack_unavail.status, AckStatus::Unsupported);
    assert!(!matches!(
        out_unavail.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));

    // 2. When available, enforce moving & Reverse interlocks fail-closed.
    let rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        boot: BootLifecycleConfig {
            can_reboot_stock: true,
            ..Default::default()
        },
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);
    let _ = eng.on_bus_alive(100);
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 120,
            gear: VehicleGear::Drive,
        }],
        200,
    );
    let (ack_moving, out_moving) = eng.handle_command(HalCommand::EnterBootMenu, 250);
    assert_eq!(ack_moving.status, AckStatus::BlockedByInterlock);
    assert!(!matches!(
        out_moving.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));

    // Stop moving, engage Reverse -> still blocked.
    let _ = eng.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
        }],
        300,
    );
    let _ = eng.on_gpio43_edge(true, 350);
    let (ack_rev, out_rev) = eng.handle_command(HalCommand::EnterBootMenu, 400);
    assert_eq!(ack_rev.status, AckStatus::BlockedByInterlock);
    assert!(!matches!(
        out_rev.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));

    // Exit Reverse -> parked with connected Guest: syncs storage + emits YieldDrmMaster(Recovery).
    let _ = eng.on_gpio43_edge(false, 450);
    eng.guest.set_connected_count(1);
    let (ack_ready, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 460);
    assert_eq!(ack_ready.status, AckStatus::Ok);

    let (ack_ok, out_ok) =
        eng.handle_command_from_peer(HalCommand::EnterBootMenu, Some(4242), 1, 500);
    assert_eq!(ack_ok.status, AckStatus::Ok);
    assert!(out_ok.persistence.guest_storage_sync);
    assert!(!matches!(
        out_ok.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
    assert!(out_ok.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Recovery,
            ..
        }
    )));

    // Cooperative CmdDrmYielded immediately triggers boot menu handover.
    let (ack_yield, out_yield) =
        eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 520);
    assert_eq!(ack_yield.status, AckStatus::Ok);
    assert!(matches!(
        out_yield.lifecycle_request,
        Some(LifecycleRequest::BootMenu)
    ));
}

#[test]
fn door_open_prewake_gpio106_wake_reverse_override_swc_and_cam_gating() {
    // 1. Door-open Pre-Wake boot (prewake_enabled=true, init_acc_on=false):
    //    starts stealth-dark, muted, 6 V camera rail OFF, LVDS PWM = 0.
    let cfg = EngineConfig {
        power: crate::power::PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        },
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    assert!(eng.power.is_prewake_active());
    assert!(eng.power.is_stealth_dark());
    assert!(eng.audio.is_muted_for_state());
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert_ne!(eng.snapshot(0).flags & MzdFlags::STEALTH_DARK, 0);
    assert_ne!(eng.snapshot(0).flags & MzdFlags::PREWAKE_ACTIVE, 0);

    // Guest finishes warming in the dark and sends CmdGuestReady:
    // modeset becomes ready, lvds_wake_requested bumps so mzd-lvds sends SleepDark (mode 6),
    // while PWM stays 0 and 6 V camera power stays OFF.
    eng.guest.set_connected_count(1);
    let (ack, ready_out) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 1 }, Some(9001), 1, 1_500);
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(ready_out.lvds_wake_requested);
    assert_eq!(eng.effective_lvds_pwm(), 0);
    let tick_dark = eng.tick(1_600);
    assert_eq!(tick_dark.bus_tx, vec![HwBusCommand::CameraPower(false)]);

    // SWC Mute / VolUp / VolDown and volume knob are suppressed during stealth-dark (no bus_tx,
    // no persist_hw_prefs, audio state unchanged).
    let init_vol = eng.audio.media_volume();
    let init_mute = eng.audio.is_music_muted();
    for ev in [
        MzdInputEvent::button(1_700, CarKey::SwcMute, true, 1),
        MzdInputEvent::button(1_710, CarKey::SwcVolUp, true, 2),
        MzdInputEvent::button(1_720, CarKey::SwcVolDown, true, 3),
        MzdInputEvent::rotary(1_730, RotaryId::Volume, 2, 4),
    ] {
        let mut inp_out = EngineStepOutput::default();
        eng.process_input(ev, 1_750, &mut inp_out);
        assert!(inp_out.bus_tx.is_empty());
        assert!(!inp_out.persistence.hw_prefs);
        assert!(inp_out.input_events.is_empty());
    }
    assert_eq!(eng.audio.media_volume(), init_vol);
    assert_eq!(eng.audio.is_music_muted(), init_mute);

    // FMVSS 111: Reverse mid-Pre-Wake snaps LVDS >= 2500 PWM + lvds_wake_requested + 6 V camera ON!
    let rev_on = eng.on_gpio43_edge(true, 2_000);
    assert!(rev_on.lvds_wake_requested);
    assert!(eng.effective_lvds_pwm() >= 2_500);
    assert!(rev_on.bus_tx.contains(&HwBusCommand::CameraPower(true)));

    // Exiting Reverse while ACC is still OFF returns cleanly to dark (PWM=0, camera OFF).
    let rev_off = eng.on_gpio43_edge(false, 3_000);
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert!(eng.power.is_stealth_dark());
    assert!(rev_off.bus_tx.contains(&HwBusCommand::CameraPower(false)));

    // Driver turns ACC ON (GPIO106 1 -> 0 debounced edge): exits stealth_dark + unmutes +
    // requests immediate LVDS cold-wake (mode 18) + restores bright PWM + powers 6 V camera!
    assert_prewake_acc_wake_and_normal_cold_boot(&mut eng);
}

fn assert_prewake_acc_wake_and_normal_cold_boot(eng: &mut MzdCoreEngine) {
    let wake_out = eng.on_gpio106_acc(true, 4_000);
    assert!(!eng.power.is_prewake_active());
    assert!(!eng.power.is_stealth_dark());
    assert!(eng.power.acc_on());
    assert!(wake_out.lvds_wake_requested);
    // Graceful wake starts cleanly at PWM=0 (zero 1-frame bright flash) and climbs smoothly
    // along the perceptual gamma-2.0 curve over WAKE_RAMP_MS (340 ms).
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert_eq!(wake_out.desired_pwm, Some(0));
    assert!(eng.backlight.has_active_ramp());
    assert!(wake_out.bus_tx.contains(&HwBusCommand::CameraPower(true)));
    assert_eq!(eng.snapshot(4_000).flags & MzdFlags::STEALTH_DARK, 0);
    assert_eq!(eng.snapshot(4_000).flags & MzdFlags::PREWAKE_ACTIVE, 0);

    let step10 = eng.tick(4_010);
    assert!(step10.desired_pwm.unwrap_or(0) >= crate::backlight::MIN_HW_DUTY);
    assert!(
        eng.effective_lvds_pwm() < 100,
        "first 10 ms wake step must rise gently off black (got {})",
        eng.effective_lvds_pwm()
    );

    // Duplicate GPIO106 / VIP ACC ON confirmation is a clean idempotent no-op (no duplicate cold-wake).
    let dup_out = eng.on_bus_events(&[HwBusEvent::AccChanged(true)], 4_100);
    assert!(!dup_out.lvds_wake_requested);

    let _ = eng.tick(4_000 + crate::backlight::WAKE_RAMP_MS);
    assert_eq!(eng.effective_lvds_pwm(), 5_000);
    assert!(!eng.backlight.has_active_ramp());

    // 2. Normal ACC-ON boot (prewake_enabled=true, init_acc_on=true): zero regression!
    let normal_cfg = EngineConfig {
        power: crate::power::PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        },
        ..EngineConfig::default()
    };
    let mut normal = MzdCoreEngine::new(normal_cfg, Arc::new(DualSourceReverse::new()));
    assert!(!normal.power.is_prewake_active());
    assert!(!normal.power.is_stealth_dark());
    assert!(normal.power.acc_on());
    assert_eq!(normal.snapshot(0).flags & MzdFlags::STEALTH_DARK, 0);
    let normal_tick = normal.tick(100);
    assert_eq!(normal_tick.bus_tx, vec![HwBusCommand::CameraPower(true)]);
}

#[test]
fn door_open_prewake_reverse_at_t0_overrides_stealth_dark_immediately() {
    let rev = Arc::new(DualSourceReverse::new());
    rev.set_gpio(true);
    let cfg = EngineConfig {
        power: crate::power::PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        },
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, rev);
    assert!(eng.power.is_prewake_active());
    assert!(eng.power.is_stealth_dark());
    // First tick activates DRM_FAILOVER ReverseCamera + powers 6 V camera rail ON.
    let t0 = eng.tick(10);
    assert!(eng.is_drm_failover_active());
    assert!(eng.effective_lvds_pwm() >= 2_500);
    assert!(t0.bus_tx.contains(&HwBusCommand::CameraPower(true)));
}

#[test]
fn first_commander_rx_latches_once_on_rotary_and_ignores_non_commander_and_repeats() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    eng.set_input_client_count(1);
    assert!(eng.first_commander_rx().is_none());

    // Non-Commander inputs (touch, volume knob, SWC keys) MUST NOT latch first_commander_rx.
    for non_cmd in [
        MzdInputEvent::touch(100, 0, InputPhase::Down, 400, 240, 1),
        MzdInputEvent::rotary(110, RotaryId::Volume, 1, 2),
        MzdInputEvent::button(120, CarKey::SwcVolUp, true, 3),
        MzdInputEvent::button(130, CarKey::SwcTrackNext, true, 4),
    ] {
        let out = eng.on_bus_events(&[HwBusEvent::Input(non_cmd)], 500);
        assert!(out.first_commander_rx.is_none());
        assert!(eng.first_commander_rx().is_none());
    }

    // First Commander rotary event latches once with exact timestamp, delta, and live flags.
    let first = eng.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::rotary(
            3_450,
            RotaryId::Commander,
            2,
            5,
        ))],
        3_450,
    );
    let expected = FirstCommanderRx {
        mono_ms: 3_450,
        kind: FirstCommanderKind::Rotary { delta: 2 },
        input_client_connected: true,
        stealth_dark: false,
        screen_off: false,
    };
    assert_eq!(first.first_commander_rx, Some(expected));
    assert_eq!(eng.first_commander_rx(), Some(expected));

    // Subsequent Commander rotary and button events MUST NOT overwrite or re-emit.
    let second = eng.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::rotary(
            4_000,
            RotaryId::Commander,
            -3,
            6,
        ))],
        4_000,
    );
    assert!(second.first_commander_rx.is_none());
    let third = eng.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::button(
            4_500,
            CarKey::CommanderPush,
            true,
            7,
        ))],
        4_500,
    );
    assert!(third.first_commander_rx.is_none());
    assert_eq!(eng.first_commander_rx(), Some(expected));

    // Flight recorder dump contains exactly ONE `first_commander_rx` entry matching the latch.
    let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 4_600);
    let log: String = dump
        .unicast_events
        .iter()
        .filter_map(|e| match e {
            HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let matches: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("first_commander_rx"))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly 1 flight entry, got: {log}"
    );
    assert!(
        matches[0].contains(
            "[    3450ms] [input] first_commander_rx type=rotary delta=+2 input_connected=true stealth_dark=false screen_off=false"
        ),
        "unexpected flight entry: {}",
        matches[0]
    );
}

#[test]
fn first_commander_rx_captures_button_and_stealth_screen_off_disconnected_state() {
    let cfg = EngineConfig {
        power: crate::power::PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        },
        ..EngineConfig::default()
    };
    let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
    assert_eq!(eng.input_client_count(), 0);
    assert!(eng.power.is_stealth_dark());
    assert!(eng.backlight.is_screen_off());

    let first = eng.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::button(
            1_200,
            CarKey::CommanderPush,
            true,
            1,
        ))],
        1_200,
    );
    let expected = FirstCommanderRx {
        mono_ms: 1_200,
        kind: FirstCommanderKind::Button {
            key: CarKey::CommanderPush,
            pressed: true,
        },
        input_client_connected: false,
        stealth_dark: true,
        screen_off: true,
    };
    assert_eq!(first.first_commander_rx, Some(expected));
    assert_eq!(eng.first_commander_rx(), Some(expected));
    assert_eq!(
        expected.format_summary(),
        "first_commander_rx type=button key=CommanderPush pressed=true input_connected=false stealth_dark=true screen_off=true"
    );

    // Subsequent rotary after ACC wakes does NOT overwrite the latched button entry.
    let _ = eng.on_gpio106_acc(true, 2_000);
    eng.set_input_client_count(1);
    let later = eng.on_bus_events(
        &[HwBusEvent::Input(MzdInputEvent::rotary(
            2_500,
            RotaryId::Commander,
            1,
            2,
        ))],
        2_500,
    );
    assert!(later.first_commander_rx.is_none());
    assert_eq!(eng.first_commander_rx(), Some(expected));
}

#[test]
fn cmd_set_backlight_scale_zero_flash_cold_reveal_reverse_bypass_and_disconnect_reset() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
    let prefs_before = eng.export_hw_prefs();

    // 1. Pre-CmdGuestReady `SetBacklightScale(28%, 380ms)`: zero persistence, PWM stays 0!
    let (ack_pre, out_pre) = eng.handle_command_from_peer(
        HalCommand::SetBacklightScale {
            scale_pct: 28,
            ramp_ms: 380,
        },
        Some(1001),
        1,
        500,
    );
    assert_eq!(ack_pre.status, AckStatus::Ok);
    assert!(!ack_pre.persisted);
    assert!(!out_pre.persistence.hw_prefs);
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert_eq!(eng.export_hw_prefs(), prefs_before);

    // 2. `CmdGuestReady` at t=1000ms unlocks modeset with `effective_lvds_pwm == 0` (ZERO
    //    5000-PWM flash!) and drops reactor poll cadence to 10 ms (100 Hz) for the ramp!
    let (ack_rdy, out_rdy) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 1_000);
    assert_eq!(ack_rdy.status, AckStatus::Ok);
    assert!(out_rdy.lvds_wake_requested);
    assert_eq!(out_rdy.desired_pwm, Some(0));
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert_eq!(eng.next_poll_timeout_ms(1_000), 10);

    // 3. 100 Hz ticks ramp smoothly 0 -> 1400 with ZERO HalEvent::Display IPC chatter!
    let mut saw_mid = false;
    for step in (10..=380).step_by(10) {
        let t_out = eng.tick(1_000 + step);
        assert!(
            !t_out
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::Display { .. })),
            "100 Hz transient scale tick must not spam HalEvent::Display"
        );
        let pwm = eng.effective_lvds_pwm();
        assert!(pwm <= 1_400);
        if step == 190 {
            // Perceptual gamma-2.0 midpoint (t=0.5) on 0 -> 1400 is 1400 * 0.25 = 350 PWM
            // (convex perceptual ramp, eliminating the harsh bottom-end pop).
            assert_eq!(pwm, 350);
            saw_mid = true;
        }
    }
    assert!(saw_mid);
    assert_eq!(eng.effective_lvds_pwm(), 1_400);
    assert_eq!(eng.next_poll_timeout_ms(1_380), 100);

    // 4. Secondary utility client (mzdctl, client_id=2) disconnecting MUST NOT reset Guest's scale!
    assert_backlight_scale_reverse_and_disconnect(&mut eng, &prefs_before);
}

fn assert_backlight_scale_reverse_and_disconnect(
    eng: &mut MzdCoreEngine,
    prefs_before: &crate::prefs::HwPrefs,
) {
    let util_disc = eng.on_peer_disconnected(2, false, true, 1, 1_400);
    assert_eq!(util_disc.desired_pwm, None);
    assert_eq!(eng.effective_lvds_pwm(), 1_400);

    // 5. FMVSS 111 Reverse 0 ms bypass snaps immediately to full 5000 PWM and restores 1400 on exit!
    let rev_in = eng.on_gpio43_edge(true, 1_500);
    assert_eq!(rev_in.desired_pwm, Some(5_000));
    assert_eq!(eng.effective_lvds_pwm(), 5_000);
    let rev_out = eng.on_gpio43_edge(false, 1_600);
    assert_eq!(rev_out.desired_pwm, Some(1_400));
    assert_eq!(eng.effective_lvds_pwm(), 1_400);

    // 6. Primary Guest crash/disconnect resets scale unconditionally to 100% (5000 PWM)!
    let disc = eng.on_peer_disconnected(1, true, false, 0, 1_700);
    assert_eq!(disc.desired_pwm, Some(5_000));
    assert_eq!(eng.effective_lvds_pwm(), 5_000);

    // 7. HwPrefs remained 100% untouched; flight recorder captured compact telemetry lines!
    assert_eq!(&eng.export_hw_prefs(), prefs_before);
    let rec = eng.flight.dump_text();
    assert!(rec.contains("scale=28% ramp=380ms pwm=0"), "log:\n{rec}");
    assert!(
        rec.contains("scale=100% ramp=0ms pwm=5000 (guest disconnect)"),
        "log:\n{rec}"
    );
}

#[test]
fn legacy_guest_without_backlight_scale_wakes_immediately_at_full_pwm() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    let (_, out) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(2002), 1, 200);
    assert!(out.lvds_wake_requested);
    assert_eq!(out.desired_pwm, Some(5_000));
    assert_eq!(eng.effective_lvds_pwm(), 5_000);
    assert!(!eng.backlight.has_active_ramp());
}

#[test]
fn secondary_mzdctl_backlight_scale_survives_cli_disconnect_and_resets_on_primary_guest_exit() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    // Primary Guest (cid=1) completes CmdGuestReady and holds the display.
    let _ = eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 100);
    assert_eq!(eng.effective_lvds_pwm(), 5_000);

    // One-shot `mzdctl backlight-scale 28 380` connects as secondary client (cid=2), sends the
    // command, and exits <1 ms later while primary Guest (cid=1) remains connected.
    let (ack, _) = eng.handle_command_from_peer(
        HalCommand::SetBacklightScale {
            scale_pct: 28,
            ramp_ms: 380,
        },
        Some(2002),
        2,
        200,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    let cli_disc = eng.on_peer_disconnected(2, false, true, 1, 201);
    assert_eq!(cli_disc.desired_pwm, None);
    assert!(eng.backlight.has_active_ramp());

    // Shorter deadline (e.g. 3 ms remaining on a BT pairing confirm timer) must NOT be delayed
    // to 10 ms by the active backlight scale ramp (`P2-1`).
    eng.bt.set_confirm_deadline_for_test(Some(204));
    assert_eq!(eng.next_poll_timeout_ms(201), 3);
    eng.bt.set_confirm_deadline_for_test(None);
    assert_eq!(eng.next_poll_timeout_ms(201), 10);

    // Ramp completes smoothly to 1400 PWM despite `mzdctl` having already exited!
    for step in (10..=380).step_by(10) {
        let _ = eng.tick(200 + step);
    }
    assert_eq!(eng.effective_lvds_pwm(), 1_400);
    assert!(!eng.backlight.has_active_ramp());

    // Primary Guest (cid=1) disconnect MUST unconditionally reset back to 100% (5000 PWM).
    let guest_disc = eng.on_peer_disconnected(1, true, false, 0, 700);
    assert_eq!(guest_disc.desired_pwm, Some(5_000));
    assert_eq!(eng.effective_lvds_pwm(), 5_000);
}

#[test]
fn lifecycle_request_merge_into_enforces_strict_precedence_and_usb_tiebreak() {
    let usb_try = LifecycleRequest::UsbUpdate(UsbUpdateRequest {
        mode: UsbUpdateMode::Try,
        bundle: sample_usb_bundle(),
    });
    let mut install_bundle = sample_usb_bundle();
    install_bundle.version = "2.1.0".to_string();
    let usb_install = LifecycleRequest::UsbUpdate(UsbUpdateRequest {
        mode: UsbUpdateMode::Install,
        bundle: install_bundle,
    });

    // 1. None preservation & initial install.
    let mut dst: Option<LifecycleRequest> = None;
    LifecycleRequest::merge_into(&mut dst, None);
    assert_eq!(dst, None);
    LifecycleRequest::merge_into(&mut dst, Some(usb_try.clone()));
    assert_eq!(dst, Some(usb_try.clone()));
    LifecycleRequest::merge_into(&mut dst, None);
    assert_eq!(dst, Some(usb_try.clone()));

    // 2. Strict total precedence: BootMenu > RebootStock > Uninstall > UsbUpdate in BOTH orders.
    let ladder = [
        usb_try.clone(),
        LifecycleRequest::Uninstall,
        LifecycleRequest::RebootStock,
        LifecycleRequest::BootMenu,
    ];
    for (lo_idx, lo) in ladder.iter().enumerate() {
        for hi in &ladder[(lo_idx + 1)..] {
            let mut asc = Some(lo.clone());
            LifecycleRequest::merge_into(&mut asc, Some(hi.clone()));
            assert_eq!(asc, Some(hi.clone()), "higher {hi:?} must override {lo:?}");

            let mut desc = Some(hi.clone());
            LifecycleRequest::merge_into(&mut desc, Some(lo.clone()));
            assert_eq!(
                desc,
                Some(hi.clone()),
                "lower {lo:?} must not clobber {hi:?}"
            );
        }
    }

    // 3. Latest UsbUpdate wins ties; higher variants stay idempotent on equal-priority merge.
    let mut tie = Some(usb_try.clone());
    LifecycleRequest::merge_into(&mut tie, Some(usb_install.clone()));
    assert_eq!(tie, Some(usb_install.clone()));

    let mut step_a = EngineStepOutput {
        lifecycle_request: Some(usb_try),
        ..Default::default()
    };
    let step_b = EngineStepOutput {
        lifecycle_request: Some(usb_install.clone()),
        ..Default::default()
    };
    crate::server::merge_step(&mut step_a, step_b);
    assert_eq!(step_a.lifecycle_request, Some(usb_install));

    let step_c = EngineStepOutput {
        lifecycle_request: Some(LifecycleRequest::RebootStock),
        ..Default::default()
    };
    crate::server::merge_step(&mut step_a, step_c);
    assert_eq!(
        step_a.lifecycle_request,
        Some(LifecycleRequest::RebootStock)
    );

    let step_d = EngineStepOutput {
        lifecycle_request: Some(LifecycleRequest::Uninstall),
        ..Default::default()
    };
    crate::server::merge_step(&mut step_a, step_d);
    assert_eq!(
        step_a.lifecycle_request,
        Some(LifecycleRequest::RebootStock)
    );
}

#[cfg(feature = "sim")]
#[test]
fn apply_staged_interlock_matrix_passes_without_usb_and_fails_closed() {
    let make_engine = |path_a_installed: bool, live_usb: bool| {
        let rev = Arc::new(DualSourceReverse::new());
        let mut cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        cfg.boot.two_stage_installed = Some(path_a_installed);
        cfg.boot.live_usb = live_usb;
        let mut eng = MzdCoreEngine::new(cfg, Arc::clone(&rev));
        eng.set_stock_backup_verified(true);
        let _ = eng.handle_command(
            HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
            100,
        );
        (eng, rev)
    };

    // 1. Installed Two-Stage, parked, ACC_ON, >= 11.0 V, !Reverse, NO USB bundle attached -> Ok!
    let (mut eng, rev) = make_engine(true, false);
    assert!(eng.current_usb_bundle().is_none());
    let (ok_ack, ok_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        200,
    );
    assert_eq!(ok_ack.status, AckStatus::Ok);
    match ok_out.lifecycle_request {
        Some(LifecycleRequest::UsbUpdate(ref req)) => {
            assert_eq!(req.mode, UsbUpdateMode::ApplyStaged);
            assert!(req.bundle.bundle_dir.is_empty());
            assert!(!req.bundle.present);
        }
        other => panic!("expected UsbUpdate(ApplyStaged), got {other:?}"),
    }

    // 2. Moving (speed > 0) -> BlockedByInterlock
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 50,
            gear: VehicleGear::Drive,
            steering_deg_x10: 0,
            parking_brake: false,
        }),
        250,
    );
    let (moving_ack, moving_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        260,
    );
    assert_eq!(moving_ack.status, AckStatus::BlockedByInterlock);
    assert!(moving_out.lifecycle_request.is_none());
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 0,
            gear: VehicleGear::Park,
            steering_deg_x10: 0,
            parking_brake: false,
        }),
        270,
    );

    // 3. Reverse engaged -> BlockedByInterlock
    rev.set_gpio(true);
    let _ = eng.on_gpio43_edge(true, 300);
    let (rev_ack, rev_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        310,
    );
    assert_eq!(rev_ack.status, AckStatus::BlockedByInterlock);
    assert!(rev_out.lifecycle_request.is_none());
    rev.set_gpio(false);
    let _ = eng.on_gpio43_edge(false, 320);

    // 4. Low battery (< 11.0 V) -> BlockedByInterlock
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 10_900 }),
        350,
    );
    let (low_ack, low_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        360,
    );
    assert_eq!(low_ack.status, AckStatus::BlockedByInterlock);
    assert!(low_out.lifecycle_request.is_none());
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::BatteryMv { mv: 12_600 }),
        370,
    );

    // 5. ACC_OFF -> BlockedByInterlock
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: false,
            ignition: IgnitionState::Off,
        }),
        400,
    );
    let (acc_ack, acc_out) = eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        410,
    );
    assert_eq!(acc_ack.status, AckStatus::BlockedByInterlock);
    assert!(acc_out.lifecycle_request.is_none());

    // 6. Live-USB Try mode -> Unsupported (even when path_a_installed == true)
    let (mut live_eng, _) = make_engine(true, true);
    let (live_ack, live_out) = live_eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        200,
    );
    assert_eq!(live_ack.status, AckStatus::Unsupported);
    assert!(live_out.lifecycle_request.is_none());

    // 7. Non-Two-Stage (path_a_installed == false) -> Unsupported
    let (mut bone_eng, _) = make_engine(false, false);
    let (bone_ack, bone_out) = bone_eng.handle_command(
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::ApplyStaged,
        },
        200,
    );
    assert_eq!(bone_ack.status, AckStatus::Unsupported);
    assert!(bone_out.lifecycle_request.is_none());
}

#[test]
fn camera_test_pattern_fails_closed_honestly_and_never_lies_ok() {
    for allow_sim_inject in [false, true] {
        let cfg = EngineConfig {
            allow_sim_inject,
            ..EngineConfig::default()
        };
        let dual_rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(cfg, dual_rev);

        // Stationary + not in Reverse -> honest Unsupported (never a lying AckStatus::Ok!).
        let (ack, _) = eng.handle_command(HalCommand::CameraTestPattern { enabled: true }, 100);
        assert_eq!(ack.status, AckStatus::Unsupported);

        // Moving -> BlockedByInterlock.
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 150,
                gear: VehicleGear::Drive,
            }],
            150,
        );
        let (ack_move, _) =
            eng.handle_command(HalCommand::CameraTestPattern { enabled: true }, 160);
        assert_eq!(ack_move.status, AckStatus::BlockedByInterlock);

        // Reverse -> InhibitedByReverse takes precedence.
        let _ = eng.on_gpio43_edge(true, 170);
        let (ack_rev, _) = eng.handle_command(HalCommand::CameraTestPattern { enabled: true }, 180);
        assert_eq!(ack_rev.status, AckStatus::InhibitedByReverse);
    }
}
