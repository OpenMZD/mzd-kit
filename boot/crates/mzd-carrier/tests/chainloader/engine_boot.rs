// SPDX-License-Identifier: GPL-3.0-or-later
//! `engine_boot` integration tests for `mzd-carrier`.

use crate::common::{Fixture, TempDir, synthetic_zimage_bytes};
use mzd_carrier::manifest::{BootManifest, EscapeHatch, MAX_UNSETTLED_BOOTS_LIMIT, SafetyPolicy};
use mzd_carrier::platform::{MockPlatform, PlatformError, PlatformEvent};
use mzd_carrier::sha256::Sha256;
use mzd_carrier::state::{
    BootState, BootStatus, StateError, load_state, plan_next_attempt, save_state_atomic,
    settle_boot, state_file_path,
};
use mzd_carrier::verify::{VerifyError, verify_all_streaming};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::collections::VecDeque;
use std::fs;
use std::process::Command;

fn assert_boot1_event_order_and_snapshots(fix: &Fixture, mock1: &MockPlatform) {
    // Assert exact platform event ordering (including post-hash, GLK2 staging & pre-kexec FMVSS 111 Reverse re-checks)!
    let expected_kexec_sha = Sha256::hash_bytes(&fix.kexec_bytes);
    assert_eq!(mock1.events.len(), 8);
    assert_eq!(mock1.events[0], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[1],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
    assert_eq!(mock1.events[2], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[3],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
    assert_eq!(mock1.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock1.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock1.events[6], PlatformEvent::CheckReverse);
    assert_eq!(
        mock1.events[7],
        PlatformEvent::KexecLoadModule {
            module_len: fix.kexec_bytes.len(),
            module_sha256: expected_kexec_sha,
        }
    );

    // Assert zero-TOCTOU exact module bytes delivered to SYS_init_module!
    assert_eq!(
        mock1.last_kexec_bytes.as_deref(),
        Some(fix.kexec_bytes.as_slice())
    );

    // Assert decremented state was ALREADY persisted & fsync'd on disk BEFORE quiesce AND BEFORE kexec!
    let snap_q = BootState::parse(
        mock1
            .state_snapshot_at_quiesce
            .as_deref()
            .expect("state must exist on disk before quiesce_storage"),
    )
    .unwrap();
    assert_eq!(snap_q.status, BootStatus::Unsettled);
    assert_eq!(snap_q.remaining_attempts, 1);

    let snap_k = BootState::parse(
        mock1
            .state_snapshot_at_kexec
            .as_deref()
            .expect("state must exist on disk before kexec_load_module"),
    )
    .unwrap();
    assert_eq!(snap_k.status, BootStatus::Unsettled);
    assert_eq!(snap_k.remaining_attempts, 1);
}

#[test]
fn anti_bootloop_decrements_before_quiesce_and_kexec_and_exhausts_safely() {
    let fix = Fixture::create(
        "bootloop",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );

    // --- Boot #1: fresh -> decrements 2 -> 1 BEFORE quiesce & kexec ---
    let mut mock1 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out1 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock1);
    assert!(matches!(
        out1,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.status == BootStatus::Unsettled
            && persisted_state.remaining_attempts == 1
            && persisted_state.boot_count == 1
    ));
    assert_boot1_event_order_and_snapshots(&fix, &mock1);

    // --- Simulate Boot #1 crashing before settle -> Boot #2: decrements 1 -> 0 ---
    let mut mock2 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out2 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock2);
    assert!(matches!(
        out2,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 0 && persisted_state.boot_count == 2
    ));
    let snap_k2 = BootState::parse(mock2.state_snapshot_at_kexec.as_deref().unwrap()).unwrap();
    assert_eq!(snap_k2.remaining_attempts, 0);

    // --- Simulate Boot #2 crashing before settle -> Boot #3: EXHAUSTED! Must fall through! ---
    let mut mock3 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out3 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock3);
    assert!(matches!(
        out3,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted {
                max_attempts: 2,
                boot_count: 2
            }
        }
    ));
    assert_eq!(
        mock3.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ],
        "exhausted boot must NEVER call quiesce_storage or kexec_load_module"
    );

    // --- Now settle resets the counter -> next boot succeeds again with remaining = 1 ---
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    let settled = settle_boot(fix.boot_dir(), &manifest).unwrap();
    assert_eq!(settled.status, BootStatus::Settled);
    assert_eq!(settled.remaining_attempts, 2);
    assert_eq!(settled.boot_count, 2);

    let mut mock4 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out4 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock4);
    assert!(matches!(
        out4,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.boot_count == 3
    ));
}

#[test]
fn corrupt_state_file_fails_closed_never_kexecs() {
    let fix = Fixture::create("corrupt-state", SafetyPolicy::default());
    fs::write(state_file_path(fix.boot_dir()), "garbage=corrupt\n!!!").unwrap();

    let mut mock = MockPlatform::default();
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::CorruptState(_)
        }
    ));
    assert!(!mock.events.iter().any(|e| matches!(
        e,
        PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
    )));
}

#[test]
fn newly_packed_manifest_resets_exhausted_counter_from_prior_broken_build() {
    let fix = Fixture::create("new-manifest-reset", SafetyPolicy::default());
    let old_manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Exhaust old manifest (remaining = 0)
    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 0,
            max_attempts: 2,
            boot_count: 2,
            manifest_sha256: Some(old_manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    // Verify old manifest is indeed blocked
    let mut m_old = MockPlatform::default();
    assert!(matches!(
        execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut m_old),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    // User updates kernel + cmu-boot.toml with a fixed kernel (without deleting state file)
    let mut new_manifest = old_manifest;
    let kernel_path = new_manifest.kernel.join_under(fix.boot_dir());
    let new_kernel_bytes = synthetic_zimage_bytes(b"FIXED-ZIMAGE-7.3.7-GREENLIGHT");
    fs::write(&kernel_path, &new_kernel_bytes).unwrap();
    new_manifest.sha256.kernel = Sha256::hash_bytes(&new_kernel_bytes);
    fs::write(&fix.manifest_path, new_manifest.to_toml_string()).unwrap();

    let mut m_new = MockPlatform::with_state_inspection(fix.boot_dir());
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut m_new);
    assert!(matches!(
        out,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.boot_count == 3
    ));
}

#[test]
fn reverse_engaged_defers_kexec_without_burning_attempt() {
    let fix = Fixture::create("reverse-engaged", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock.events, vec![PlatformEvent::CheckReverse]);
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "deferring on Reverse must NOT decrement attempt counter"
    );
}

#[test]
fn reverse_probe_error_fails_closed_for_fmvss_111() {
    let fix = Fixture::create("reverse-probe-err", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_result: Err(PlatformError::ReverseProbe("sysfs missing".into())),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseProbeFailed(_)
        }
    ));
    assert!(load_state(fix.boot_dir()).unwrap().is_none());
}

#[test]
fn defer_on_reverse_false_allows_boot_even_when_reverse_is_high() {
    let fix = Fixture::create(
        "reverse-disabled",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: false,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );
    let mut mock = MockPlatform {
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(out, BootOutcome::Chainloaded { .. }));
    assert!(!mock.events.contains(&PlatformEvent::CheckReverse));
}

#[test]
fn hold_back_escape_hatch_skips_kexec_without_burning_attempt() {
    let fix = Fixture::create("hold-back", SafetyPolicy::default());
    let mut mock = MockPlatform {
        escape_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::EscapeHatchTriggered(EscapeHatch::HoldBack)
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ]
    );
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "hold-back escape hatch must NOT burn an anti-bootloop attempt"
    );
}

#[test]
fn escape_hatch_none_skips_hold_back_check() {
    let fix = Fixture::create(
        "escape-none",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::None,
        },
    );
    let mut mock = MockPlatform {
        escape_result: Ok(true),
        ..MockPlatform::default()
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(out, BootOutcome::Chainloaded { .. }));
    assert!(
        !mock
            .events
            .iter()
            .any(|e| matches!(e, PlatformEvent::CheckEscapeHatch(_)))
    );
}

#[test]
fn storage_quiesce_failure_aborts_before_kexec() {
    let fix = Fixture::create("quiesce-fail", SafetyPolicy::default());
    let mut mock = MockPlatform {
        quiesce_result: Err(PlatformError::StorageQuiesce("EBUSY".into())),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StorageQuiesceFailed(_)
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::QuiesceStorage,
        ]
    );
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn kexec_failure_returns_fallthrough_restores_storage_and_keeps_decremented_counter() {
    let fix = Fixture::create("kexec-fail", SafetyPolicy::default());
    let mut mock = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("EINVAL".into())),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    let expected_kexec_sha = Sha256::hash_bytes(&fix.kexec_bytes);
    assert_eq!(mock.events.len(), 10);
    assert_eq!(mock.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock.events[6], PlatformEvent::CheckReverse);
    assert_eq!(
        mock.events[7],
        PlatformEvent::KexecLoadModule {
            module_len: fix.kexec_bytes.len(),
            module_sha256: expected_kexec_sha,
        }
    );
    assert_eq!(mock.events[8], PlatformEvent::ClearStagedKernel);
    assert_eq!(mock.events[9], PlatformEvent::RestoreStorage);
    let persisted = load_state(fix.boot_dir()).unwrap().unwrap();
    assert_eq!(persisted.status, BootStatus::Unsettled);
    assert_eq!(persisted.remaining_attempts, 1);
}

#[test]
fn dry_run_has_zero_side_effects_on_disk() {
    let fix = Fixture::create("dry-run", SafetyPolicy::default());
    let mut mock = MockPlatform::default();

    let outcome = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock);
    assert!(matches!(
        outcome,
        DryRunOutcome::WouldChainload {
            ref planned_state,
            ..
        } if planned_state.remaining_attempts == 1 && planned_state.boot_count == 1
    ));
    assert!(
        !state_file_path(fix.boot_dir()).exists(),
        "dry-run must NOT create or mutate cmu-boot.state"
    );
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ],
        "dry-run must NEVER call quiesce_storage or kexec_load_module"
    );
}

#[test]
fn lowering_max_unsettled_boots_clamps_remaining_attempts() {
    let fix = Fixture::create(
        "clamp-max",
        SafetyPolicy {
            max_unsettled_boots: 5,
            defer_on_reverse: false,
            escape_hatch: EscapeHatch::None,
        },
    );
    let mut manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    // Simulate prior unsettled state with 4 remaining out of 5
    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 4,
            max_attempts: 5,
            boot_count: 1,
            manifest_sha256: Some(manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    // Operator lowers max_unsettled_boots to 2 (same payloads -> same fingerprint)
    manifest.safety.max_unsettled_boots = 2;
    fs::write(&fix.manifest_path, manifest.to_toml_string()).unwrap();

    let mut mock = MockPlatform::default();
    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 1 && persisted_state.max_attempts == 2
    ));
}

#[test]
fn mid_hash_reverse_aborts_before_burning_attempt_or_quiesce() {
    let fix = Fixture::create("mid-hash-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(true)]),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
        ]
    );
    assert!(
        load_state(fix.boot_dir()).unwrap().is_none(),
        "mid-hash Reverse must abort BEFORE burning an anti-bootloop attempt"
    );
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn late_reverse_after_quiesce_restores_storage_and_skips_kexec() {
    let fix = Fixture::create("late-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock.events.len(), 9);
    assert_eq!(mock.events[4], PlatformEvent::QuiesceStorage);
    assert!(matches!(
        mock.events[5],
        PlatformEvent::StageKernelCachedV2 { .. }
    ));
    assert_eq!(mock.events[6], PlatformEvent::CheckReverse);
    assert_eq!(mock.events[7], PlatformEvent::ClearStagedKernel);
    assert_eq!(mock.events[8], PlatformEvent::RestoreStorage);
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn plan_next_attempt_rejects_zero_or_excessive_max_unsettled_boots() {
    let fix = Fixture::create("zero-max-policy", SafetyPolicy::default());
    let mut manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Direct API caller constructing max_unsettled_boots = 0 must NEVER wrap 0u32 - 1 -> u32::MAX!
    manifest.safety.max_unsettled_boots = 0;
    assert!(matches!(
        plan_next_attempt(None, &manifest),
        Err(StateError::InvalidPolicy { .. })
    ));

    // Also guard > MAX_UNSETTLED_BOOTS_LIMIT
    manifest.safety.max_unsettled_boots = MAX_UNSETTLED_BOOTS_LIMIT + 1;
    assert!(matches!(
        plan_next_attempt(None, &manifest),
        Err(StateError::InvalidPolicy { .. })
    ));
}

#[test]
fn boot_state_rejects_duplicate_keys() {
    let dup = "\
schema = 1
status = \"unsettled\"
remaining_attempts = 1
remaining_attempts = 99
max_attempts = 2
boot_count = 1
";
    assert!(
        BootState::parse(dup).is_err(),
        "duplicate keys in cmu-boot.state must fail closed"
    );
}

#[cfg(unix)]
#[test]
fn symlink_state_stale_tmp_symlink_and_intermediate_dir_symlink_are_handled_safely() {
    use std::os::unix::fs::symlink;

    // 1. Symlink at cmu-boot.state is rejected by load_state (O_NOFOLLOW)
    let dir = TempDir::new("symlink-state");
    let outside = TempDir::new("symlink-state-outside");
    let outside_target = outside.path().join("secret.txt");
    fs::write(&outside_target, "UNTOUCHED").unwrap();

    symlink(&outside_target, state_file_path(dir.path())).unwrap();
    assert!(load_state(dir.path()).is_err());
    fs::remove_file(state_file_path(dir.path())).unwrap();

    // 2. Pre-existing symlink at cmu-boot.state.tmp is unlinked safely without overwriting target!
    let tmp_path = dir.path().join("cmu-boot.state.tmp");
    symlink(&outside_target, &tmp_path).unwrap();
    let sample_state = BootState {
        schema: 1,
        status: BootStatus::Settled,
        remaining_attempts: 2,
        max_attempts: 2,
        boot_count: 0,
        manifest_sha256: None,
        skip_next_boot: false,
    };
    save_state_atomic(dir.path(), &sample_state).unwrap();
    assert_eq!(
        fs::read_to_string(&outside_target).unwrap(),
        "UNTOUCHED",
        "stale .tmp symlink target must NEVER be overwritten"
    );
    assert!(load_state(dir.path()).unwrap().is_some());

    // 3. Intermediate directory symlink inside boot_dir (`boot -> outside_dir`) rejected by openat(O_NOFOLLOW)
    let fix = Fixture::create("intermediate-dir-symlink", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();
    let relocated = TempDir::new("relocated-boot-dir");
    let real_boot = fix.boot_dir().join("boot");
    let dst_boot = relocated.path().join("boot");
    fs::rename(&real_boot, &dst_boot).unwrap();
    symlink(&dst_boot, &real_boot).unwrap();

    assert!(matches!(
        verify_all_streaming(fix.boot_dir(), &manifest),
        Err(VerifyError::SymlinkRejected { .. })
    ));
}

#[test]
fn skip_once_arms_clears_on_next_boot_with_exit_14_and_never_burns_attempts() {
    use mzd_carrier::request_skip_once;

    let fix = Fixture::create("skip-once-flow", SafetyPolicy::default());
    let manifest = BootManifest::from_file(&fix.manifest_path).unwrap();

    // Start from a settled state with 1 prior boot and 2/2 remaining attempts
    let settled = settle_boot(fix.boot_dir(), &manifest).unwrap();
    assert_eq!(settled.remaining_attempts, 2);
    assert!(!settled.skip_next_boot);

    // 1. Arm skip-once (Settings -> System -> Reboot to Stock Mazda, #29)
    let armed = request_skip_once(fix.boot_dir(), &manifest).unwrap();
    assert!(armed.skip_next_boot);
    assert_eq!(armed.remaining_attempts, 2);
    assert_eq!(armed.status, BootStatus::Settled);

    // 2. dry-run observes skip_next_boot -> WouldFallthrough(SkipOnceRequested, exit 14) with ZERO disk writes!
    let mut mock_dry = MockPlatform::default();
    let dry = dry_run(fix.boot_dir(), &fix.manifest_path, &mut mock_dry);
    assert!(matches!(
        dry,
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::SkipOnceRequested,
            ..
        }
    ));
    assert_eq!(FallthroughReason::SkipOnceRequested.exit_code(), 14);
    assert!(
        load_state(fix.boot_dir()).unwrap().unwrap().skip_next_boot,
        "dry-run must NEVER mutate skip_next_boot on disk"
    );

    // 3. Real boot consumes skip_next_boot, clears it atomically, exits 14, burns ZERO attempts, never kexecs!
    let mut mock_skip = MockPlatform::default();
    let out1 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_skip);
    assert!(matches!(
        out1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::SkipOnceRequested
        }
    ));
    assert!(
        !mock_skip.events.iter().any(|e| matches!(
            e,
            PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
        )),
        "skip-once must fall through cleanly without quiesce or kexec"
    );
    let after_skip = load_state(fix.boot_dir()).unwrap().unwrap();
    assert!(!after_skip.skip_next_boot, "skip_next_boot must auto-clear");
    assert_eq!(
        after_skip.remaining_attempts, 2,
        "skip-once must NOT burn remaining_attempts"
    );
    assert_eq!(after_skip.status, BootStatus::Settled);

    // 4. Next ignition boots Greenlight OS automatically!
    let mut mock_next = MockPlatform::default();
    let out2 = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_next);
    assert!(matches!(out2, BootOutcome::Chainloaded { .. }));

    // 5. CLI `mzd-carrier skip-once --boot-dir <DIR>` end-to-end check
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let skip_cmd = std::process::Command::new(bin)
        .args(["skip-once", "--boot-dir", fix.boot_dir().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        skip_cmd.status.success(),
        "skip-once CLI failed: {}",
        String::from_utf8_lossy(&skip_cmd.stderr)
    );
    assert!(
        String::from_utf8_lossy(&skip_cmd.stdout).contains("SKIP_ONCE_OK: skip_next_boot=true")
    );

    // CLI dry-run exits 14 while skip-once is armed
    let gpio = TempDir::new("skip-once-gpio");
    let rev_gpio = gpio.path().join("reverse");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_cmd = std::process::Command::new(bin)
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
            "--reverse-active-low",
        ])
        .output()
        .unwrap();
    assert_eq!(dry_cmd.status.code(), Some(14));
    assert!(String::from_utf8_lossy(&dry_cmd.stderr).contains("SKIP_ONCE_REQUESTED"));

    // Invalid skip_next_boot value in cmu-boot.state fails closed as Corrupt
    assert!(BootState::parse("schema=1\nstatus=settled\nremaining_attempts=2\nmax_attempts=2\nboot_count=0\nskip_next_boot=maybe\n").is_err());
    // Legacy state file without skip_next_boot still parses with skip_next_boot == false
    let legacy = BootState::parse(
        "schema=1\nstatus=settled\nremaining_attempts=2\nmax_attempts=2\nboot_count=3\n",
    )
    .unwrap();
    assert!(!legacy.skip_next_boot);
}

#[test]
fn no_bootloop_track_skips_state_checks_and_writes_while_enforcing_reverse_and_sha() {
    let fix = Fixture::create(
        "no-bootloop-track",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );
    let state_path = state_file_path(fix.boot_dir());

    // 1. Fresh bundle with skip_bootloop_tracking=true NEVER creates cmu-boot.state.
    let mut mock_fresh = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_fresh = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_fresh);
    assert!(matches!(out_fresh, BootOutcome::Chainloaded { .. }));
    assert!(
        !state_path.exists(),
        "--no-bootloop-track must never create cmu-boot.state"
    );

    // 2. Exhausted cmu-boot.state (remaining_attempts=0): default cold-boot STILL fails closed (rc=12),
    //    while --no-bootloop-track succeeds and leaves cmu-boot.state untouched.
    let exhausted = BootState {
        schema: 1,
        status: BootStatus::Unsettled,
        remaining_attempts: 0,
        max_attempts: 2,
        boot_count: 2,
        manifest_sha256: Some(
            BootManifest::from_file(&fix.manifest_path)
                .unwrap()
                .fingerprint(),
        ),
        skip_next_boot: false,
    };
    save_state_atomic(fix.boot_dir(), &exhausted).unwrap();
    let raw_before = fs::read_to_string(&state_path).unwrap();

    let mut mock_strict = MockPlatform::default();
    let out_strict = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_strict);
    assert!(matches!(
        out_strict,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    let mut mock_interactive = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_int = execute_boot(
        fix.boot_dir(),
        &fix.manifest_path,
        "",
        &mut mock_interactive,
    );
    assert!(matches!(out_int, BootOutcome::Chainloaded { .. }));
    assert_eq!(
        fs::read_to_string(&state_path).unwrap(),
        raw_before,
        "--no-bootloop-track must never mutate cmu-boot.state"
    );

    // 3. CLI `dry-run --no-bootloop-track` also succeeds on exhausted state (rc=0),
    //    whereas default `dry-run` returns rc=12.
    let rev_clear = fix.dir.path().join("rev_clear");
    fs::write(&rev_clear, "1\n").unwrap();
    let cli_strict = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_clear.to_str().unwrap(),
            "--reverse-active-low",
        ])
        .output()
        .expect("run strict dry-run");
    assert_eq!(cli_strict.status.code(), Some(12));

    let cli_skip = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "dry-run",
            "--boot-dir",
            fix.boot_dir().to_str().unwrap(),
            "--reverse-gpio",
            rev_clear.to_str().unwrap(),
            "--reverse-active-low",
            "--no-bootloop-track",
        ])
        .output()
        .expect("run --no-bootloop-track dry-run");
    assert_eq!(
        cli_skip.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&cli_skip.stderr)
    );

    // 4. Reverse gear (FMVSS 111) & SHA-256 verification remain strictly enforced!
    let mut mock_rev = MockPlatform {
        skip_bootloop_tracking: true,
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };
    let out_rev = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_rev);
    assert!(matches!(
        out_rev,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));

    fs::write(
        fix.boot_dir().join("boot/zImage-7.3.7-greenlight"),
        b"corrupted",
    )
    .unwrap();
    let mut mock_sha = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_sha = execute_boot(fix.boot_dir(), &fix.manifest_path, "", &mut mock_sha);
    assert!(matches!(
        out_sha,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(_)
        }
    ));
}
