// SPDX-License-Identifier: GPL-3.0-or-later
//! `engine_boot` integration tests for `.mzd`-only `mzd-carrier`.

use crate::common::{
    Fixture, MockPlatform, MzdFixtureSpec, PlatformEvent, TempDir, synthetic_dtb_bytes,
    synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes, synthetic_zimage_bytes,
    write_stored_zip, write_test_mzd_bundle,
};
use mzd_carrier::manifest::{EscapeHatch, SafetyPolicy};
use mzd_carrier::platform::PlatformError;
use mzd_carrier::sha256::Sha256;
use mzd_carrier::verify::{VerifyError, verify_and_load_mzd_boot_payloads, verify_mzd_streaming};
use mzd_carrier::{BootOutcome, DryRunOutcome, FallthroughReason, dry_run, execute_boot};
use std::collections::VecDeque;
use std::process::Command;

#[test]
fn execute_boot_enforces_exact_interlock_verify_quiesce_stage_kexec_order() {
    let fix = Fixture::create(
        "boot-order",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );

    let mut mock = MockPlatform::default();
    let out = execute_boot(&fix.bundle_path, "", &mut mock);
    assert!(matches!(out, BootOutcome::Chainloaded { .. }));

    let expected_kexec_sha = Sha256::hash_bytes(&fix.kexec_bytes);
    assert_eq!(mock.events.len(), 8);
    assert_eq!(mock.events[0], PlatformEvent::CheckReverse);
    assert_eq!(
        mock.events[1],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
    assert_eq!(mock.events[2], PlatformEvent::CheckReverse);
    assert_eq!(
        mock.events[3],
        PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack)
    );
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
    assert_eq!(
        mock.last_kexec_bytes.as_deref(),
        Some(fix.kexec_bytes.as_slice())
    );
}

#[test]
fn reverse_engaged_defers_kexec_fail_closed() {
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
fn hold_back_escape_hatch_skips_kexec() {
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
        ..MockPlatform::default()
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
fn kexec_failure_returns_fallthrough_clears_staging_and_restores_storage() {
    let fix = Fixture::create("kexec-fail", SafetyPolicy::default());
    let mut mock = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("EINVAL".into())),
        ..MockPlatform::default()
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
}

#[test]
fn dry_run_has_zero_side_effects_on_disk() {
    let fix = Fixture::create("dry-run", SafetyPolicy::default());
    let mut mock = MockPlatform::default();

    let outcome = dry_run(&fix.bundle_path, &mut mock);
    assert!(matches!(outcome, DryRunOutcome::WouldChainload { .. }));
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
        ]
    );
}

#[test]
fn mid_hash_reverse_aborts_before_quiesce() {
    let fix = Fixture::create("mid-hash-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(true)]),
        ..MockPlatform::default()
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
    assert!(mock.last_kexec_bytes.is_none());
}

#[test]
fn late_reverse_after_quiesce_restores_storage_and_skips_kexec() {
    let fix = Fixture::create("late-reverse", SafetyPolicy::default());
    let mut mock = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::default()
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

#[cfg(unix)]
#[test]
fn symlink_mzd_bundle_is_rejected_fail_closed() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("symlink-mzd-dir");
    let fix = Fixture::create("symlink-mzd", SafetyPolicy::default());
    let link = dir.path().join("link.mzd");
    symlink(&fix.bundle_path, &link).unwrap();
    assert!(matches!(
        verify_mzd_streaming(&link),
        Err(VerifyError::BundleOpen { .. })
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
    let mut mock_bad = MockPlatform::default();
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
