// SPDX-License-Identifier: GPL-3.0-or-later
//! `engine_boot` integration tests for `.mzd`-only `mzd-carrier`.

use crate::common::{
    Fixture, MzdFixtureSpec, TempDir, synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes,
    synthetic_initramfs_bytes, synthetic_zimage_bytes, write_stored_zip, write_test_mzd_bundle,
};
use mzd_carrier::manifest::{EscapeHatch, MAX_UNSETTLED_BOOTS_LIMIT, SafetyPolicy};
use mzd_carrier::platform::{MockPlatform, PlatformError, PlatformEvent};
use mzd_carrier::sha256::Sha256;
use mzd_carrier::state::{
    BootState, BootStatus, StateError, load_state, plan_next_attempt, save_state_atomic,
    settle_boot, state_file_path,
};
use mzd_carrier::verify::{VerifyError, verify_and_load_mzd_boot_payloads, verify_mzd_streaming};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::collections::VecDeque;
use std::fs;
use std::process::Command;

fn assert_boot1_event_order_and_snapshots(fix: &Fixture, mock1: &MockPlatform) {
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

    assert_eq!(
        mock1.last_kexec_bytes.as_deref(),
        Some(fix.kexec_bytes.as_slice())
    );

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

    // Boot #1: fresh -> decrements 2 -> 1 BEFORE quiesce & kexec
    let mut mock1 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out1 = execute_boot(&fix.bundle_path, "", &mut mock1);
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

    // Boot #2: decrements 1 -> 0
    let mut mock2 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out2 = execute_boot(&fix.bundle_path, "", &mut mock2);
    assert!(matches!(
        out2,
        BootOutcome::Chainloaded {
            ref persisted_state,
            ..
        } if persisted_state.remaining_attempts == 0 && persisted_state.boot_count == 2
    ));
    let snap_k2 = BootState::parse(mock2.state_snapshot_at_kexec.as_deref().unwrap()).unwrap();
    assert_eq!(snap_k2.remaining_attempts, 0);

    // Boot #3: EXHAUSTED -> fallthrough!
    let mut mock3 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out3 = execute_boot(&fix.bundle_path, "", &mut mock3);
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
        ]
    );

    // Settle resets counter -> next boot succeeds with remaining = 1
    let settled = settle_boot(fix.boot_dir(), &fix.manifest).unwrap();
    assert_eq!(settled.status, BootStatus::Settled);
    assert_eq!(settled.remaining_attempts, 2);
    assert_eq!(settled.boot_count, 2);

    let mut mock4 = MockPlatform::with_state_inspection(fix.boot_dir());
    let out4 = execute_boot(&fix.bundle_path, "", &mut mock4);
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
    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 0,
            max_attempts: 2,
            boot_count: 2,
            manifest_sha256: Some(fix.manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    let mut m_old = MockPlatform::default();
    assert!(matches!(
        execute_boot(&fix.bundle_path, "", &mut m_old),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    // User replaces the .mzd bundle with a fixed kernel (without deleting state file)
    let new_kernel_bytes = synthetic_zimage_bytes(b"FIXED-ZIMAGE-7.3.7-GREENLIGHT");
    write_test_mzd_bundle(
        &fix.bundle_path,
        &MzdFixtureSpec::new(
            "Greenlight OS 0.1.0",
            Some(&fix.kexec_bytes),
            &new_kernel_bytes,
            &fix.dtb_bytes,
            Some(("os/initramfs.cpio.gz", &fix.initramfs_bytes)),
        ),
    );

    let mut m_new = MockPlatform::with_state_inspection(fix.boot_dir());
    let out = execute_boot(&fix.bundle_path, "", &mut m_new);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
    assert!(matches!(
        out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock.events, vec![PlatformEvent::CheckReverse]);
    assert!(load_state(fix.boot_dir()).unwrap().is_none());
}

#[test]
fn reverse_probe_error_fails_closed_for_fmvss_111() {
    let fix = Fixture::create("reverse-probe-err", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_result: Err(PlatformError::ReverseProbe("sysfs missing".into())),
        ..MockPlatform::default()
    };

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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
    assert!(load_state(fix.boot_dir()).unwrap().is_none());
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let outcome = dry_run(&fix.bundle_path, &mut mock);
    assert!(matches!(
        outcome,
        DryRunOutcome::WouldChainload {
            ref planned_state,
            ..
        } if planned_state.remaining_attempts == 1 && planned_state.boot_count == 1
    ));
    assert!(!state_file_path(fix.boot_dir()).exists());
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ]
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
    save_state_atomic(
        fix.boot_dir(),
        &BootState {
            schema: 1,
            status: BootStatus::Unsettled,
            remaining_attempts: 4,
            max_attempts: 5,
            boot_count: 1,
            manifest_sha256: Some(fix.manifest.fingerprint()),
            skip_next_boot: false,
        },
    )
    .unwrap();

    // Operator lowers max_unsettled_boots to 2 (same payloads -> same fingerprint)
    write_test_mzd_bundle(
        &fix.bundle_path,
        &MzdFixtureSpec {
            name: "Greenlight OS 0.1.0",
            cmdline: Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro"),
            safety: SafetyPolicy {
                max_unsettled_boots: 2,
                defer_on_reverse: false,
                escape_hatch: EscapeHatch::None,
            },
            kexec_module: Some(&fix.kexec_bytes),
            kernel: &fix.kernel_bytes,
            dtb: &fix.dtb_bytes,
            initramfs: Some(("os/initramfs.cpio.gz", &fix.initramfs_bytes)),
            kexec_sha_override: None,
            kernel_sha_override: None,
            dtb_sha_override: None,
            initramfs_sha_override: None,
        },
    );

    let mut mock = MockPlatform::default();
    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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
    assert!(load_state(fix.boot_dir()).unwrap().is_none());
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn late_reverse_after_quiesce_restores_storage_and_skips_kexec() {
    let fix = Fixture::create("late-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::with_state_inspection(fix.boot_dir())
    };

    let out = execute_boot(&fix.bundle_path, "", &mut mock);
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
    let mut manifest = fix.manifest;

    manifest.safety.max_unsettled_boots = 0;
    assert!(matches!(
        plan_next_attempt(None, &manifest),
        Err(StateError::InvalidPolicy { .. })
    ));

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
    assert!(BootState::parse(dup).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_state_stale_tmp_symlink_and_symlink_mzd_are_handled_safely() {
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
    assert_eq!(fs::read_to_string(&outside_target).unwrap(), "UNTOUCHED");
    assert!(load_state(dir.path()).unwrap().is_some());

    // 3. Symlinked `.mzd` bundle is rejected fail-closed (`O_NOFOLLOW`).
    let fix = Fixture::create("symlink-mzd", SafetyPolicy::default());
    let link = dir.path().join("link.mzd");
    symlink(&fix.bundle_path, &link).unwrap();
    assert!(matches!(
        verify_mzd_streaming(&link),
        Err(VerifyError::BundleOpen { .. })
    ));
}

#[test]
fn skip_once_arms_clears_on_next_boot_with_exit_14_and_never_burns_attempts() {
    use mzd_carrier::request_skip_once;

    let fix = Fixture::create("skip-once-flow", SafetyPolicy::default());

    let settled = settle_boot(fix.boot_dir(), &fix.manifest).unwrap();
    assert_eq!(settled.remaining_attempts, 2);
    assert!(!settled.skip_next_boot);

    let armed = request_skip_once(fix.boot_dir(), &fix.manifest).unwrap();
    assert!(armed.skip_next_boot);
    assert_eq!(armed.remaining_attempts, 2);
    assert_eq!(armed.status, BootStatus::Settled);

    let mut mock_dry = MockPlatform::default();
    let dry = dry_run(&fix.bundle_path, &mut mock_dry);
    assert!(matches!(
        dry,
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::SkipOnceRequested,
            ..
        }
    ));
    assert_eq!(FallthroughReason::SkipOnceRequested.exit_code(), 14);
    assert!(load_state(fix.boot_dir()).unwrap().unwrap().skip_next_boot);

    let mut mock_skip = MockPlatform::default();
    let out1 = execute_boot(&fix.bundle_path, "", &mut mock_skip);
    assert!(matches!(
        out1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::SkipOnceRequested
        }
    ));
    assert!(!mock_skip.events.iter().any(|e| matches!(
        e,
        PlatformEvent::QuiesceStorage | PlatformEvent::KexecLoadModule { .. }
    )));
    let after_skip = load_state(fix.boot_dir()).unwrap().unwrap();
    assert!(!after_skip.skip_next_boot);
    assert_eq!(after_skip.remaining_attempts, 2);

    let mut mock_next = MockPlatform::default();
    let out2 = execute_boot(&fix.bundle_path, "", &mut mock_next);
    assert!(matches!(out2, BootOutcome::Chainloaded { .. }));

    // CLI `mzd-carrier skip-once --bundle <FILE.mzd>`
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let skip_cmd = Command::new(bin)
        .args(["skip-once", "--bundle", fix.bundle_path.to_str().unwrap()])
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

    let gpio = TempDir::new("skip-once-gpio");
    let rev_gpio = gpio.path().join("reverse");
    fs::write(&rev_gpio, "1\n").unwrap();
    let dry_cmd = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            fix.bundle_path.to_str().unwrap(),
            "--reverse-gpio",
            rev_gpio.to_str().unwrap(),
            "--reverse-active-low",
        ])
        .output()
        .unwrap();
    assert_eq!(dry_cmd.status.code(), Some(14));
    assert!(String::from_utf8_lossy(&dry_cmd.stderr).contains("SKIP_ONCE_REQUESTED"));

    assert!(BootState::parse("schema=1\nstatus=settled\nremaining_attempts=2\nmax_attempts=2\nboot_count=0\nskip_next_boot=maybe\n").is_err());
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

    let mut mock_fresh = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    let out_fresh = execute_boot(&fix.bundle_path, "", &mut mock_fresh);
    assert!(matches!(out_fresh, BootOutcome::Chainloaded { .. }));
    assert!(!state_path.exists());

    let exhausted = BootState {
        schema: 1,
        status: BootStatus::Unsettled,
        remaining_attempts: 0,
        max_attempts: 2,
        boot_count: 2,
        manifest_sha256: Some(fix.manifest.fingerprint()),
        skip_next_boot: false,
    };
    save_state_atomic(fix.boot_dir(), &exhausted).unwrap();
    let raw_before = fs::read_to_string(&state_path).unwrap();

    let mut mock_strict = MockPlatform::default();
    assert!(matches!(
        execute_boot(&fix.bundle_path, "", &mut mock_strict),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::AttemptsExhausted { .. }
        }
    ));

    let mut mock_interactive = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    assert!(matches!(
        execute_boot(&fix.bundle_path, "", &mut mock_interactive),
        BootOutcome::Chainloaded { .. }
    ));
    assert_eq!(fs::read_to_string(&state_path).unwrap(), raw_before);

    let rev_clear = fix.dir.path().join("rev_clear");
    fs::write(&rev_clear, "1\n").unwrap();
    let cli_strict = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args([
            "dry-run",
            "--bundle",
            fix.bundle_path.to_str().unwrap(),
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
            "--bundle",
            fix.bundle_path.to_str().unwrap(),
            "--reverse-gpio",
            rev_clear.to_str().unwrap(),
            "--reverse-active-low",
            "--no-bootloop-track",
        ])
        .output()
        .expect("run --no-bootloop-track dry-run");
    assert_eq!(cli_skip.status.code(), Some(0));

    let mut mock_rev = MockPlatform {
        skip_bootloop_tracking: true,
        reverse_result: Ok(true),
        ..MockPlatform::default()
    };
    assert!(matches!(
        execute_boot(&fix.bundle_path, "", &mut mock_rev),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
}

#[test]
fn mzd_bundle_verify_dry_run_and_execute_boot_enforces_interlocks_and_cli() {
    let dir = TempDir::new("mzd-carrier-bundle");
    let kexec_bytes = synthetic_glk2_jump_module_bytes(b"MZD-KEXEC");
    let kernel_bytes = synthetic_zimage_bytes(b"MZD-KERNEL");
    let dtb_bytes = synthetic_dtb_bytes(b"MZD-DTB");
    let initramfs_bytes = synthetic_initramfs_bytes(b"MZD-INITRD");

    let mzd_path = dir.path().join("greenlight-2.0.0.mzd");
    write_test_mzd_bundle(
        &mzd_path,
        &MzdFixtureSpec::new(
            "Greenlight",
            Some(&kexec_bytes),
            &kernel_bytes,
            &dtb_bytes,
            Some(("os/initramfs.cpio.gz", &initramfs_bytes)),
        ),
    );

    let (m, rep) = verify_mzd_streaming(&mzd_path).expect("verify_mzd_streaming");
    assert_eq!(m.name, "Greenlight");
    assert_eq!(rep.payloads.len(), 4);
    let (_, loaded) =
        verify_and_load_mzd_boot_payloads(&mzd_path).expect("verify_and_load_mzd_boot_payloads");
    assert_eq!(loaded.module_bytes, kexec_bytes);
    assert_eq!(loaded.staged_buffers.kernel_bytes, kernel_bytes);
    assert_eq!(loaded.staged_buffers.dtb_bytes, dtb_bytes);
    assert_eq!(
        loaded.staged_buffers.initramfs_bytes.as_deref(),
        Some(initramfs_bytes.as_slice())
    );

    // Tampered `.mzd` fails closed with Integrity (rc=11).
    let mut bad_k = kernel_bytes.clone();
    bad_k[64] ^= 0xff;
    let bad_mzd = dir.path().join("tampered.mzd");
    let manifest_toml = format!(
        "schema = 2\nname = \"Greenlight\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"boot/kexec.ko\" = \"{}\"\n\"os/zImage\" = \"{}\"\n\
         \"os/board.dtb\" = \"{}\"\n\"os/initramfs.cpio.gz\" = \"{}\"\n",
        Sha256::hash_bytes(&kexec_bytes),
        Sha256::hash_bytes(&kernel_bytes),
        Sha256::hash_bytes(&dtb_bytes),
        Sha256::hash_bytes(&initramfs_bytes),
    );
    write_stored_zip(
        &bad_mzd,
        &[
            ("manifest.toml", manifest_toml.as_bytes()),
            ("boot/kexec.ko", &kexec_bytes),
            ("os/zImage", &bad_k),
            ("os/board.dtb", &dtb_bytes),
            ("os/initramfs.cpio.gz", &initramfs_bytes),
        ],
    );
    let mut mock_bad = MockPlatform {
        skip_bootloop_tracking: true,
        ..MockPlatform::default()
    };
    assert!(matches!(
        execute_boot(&bad_mzd, "", &mut mock_bad),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(VerifyError::HashMismatch { .. })
        }
    ));

    // CLI rejects retired `--boot-dir` flag cleanly (exit 1).
    let cli_retired = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args(["verify", "--boot-dir", dir.path().to_str().unwrap()])
        .output()
        .expect("run retired --boot-dir");
    assert_eq!(cli_retired.status.code(), Some(1));
}
