// SPDX-License-Identifier: GPL-3.0-or-later
//! Real `CarrierPlatform` dry-run interlock & `.mzd` bundle verification integration tests.

use crate::common::{
    Fixture, MzdFixtureSpec, TempDir, synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes,
    synthetic_initramfs_bytes, synthetic_zimage_bytes, write_stored_zip, write_test_mzd_bundle,
};
use mzd_carrier::manifest::{EscapeHatch, SafetyPolicy};
use mzd_carrier::platform::{CarrierPlatform, PlatformConfig};
use mzd_carrier::sha256::Sha256;
use mzd_carrier::verify::{VerifyError, verify_and_load_mzd_boot_payloads, verify_mzd_streaming};
use mzd_carrier::{DryRunOutcome, FallthroughReason, dry_run};
use std::fs;
use std::path::Path;
use std::process::Command;

fn platform_with_files(rev_gpio: &Path, escape_flag: &Path) -> CarrierPlatform {
    CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![rev_gpio.to_path_buf()],
        explicit_reverse_gpio: true,
        reverse_gpio_export_num: None,
        escape_flag_paths: vec![escape_flag.to_path_buf()],
        input_dev_dir: rev_gpio.parent().unwrap().join("no-input"),
        ..PlatformConfig::default()
    })
}

#[test]
fn dry_run_enforces_reverse_interlock_fail_closed_and_opt_out() {
    let fix = Fixture::create("reverse-interlock", SafetyPolicy::default());
    let rev = fix.boot_dir().join("rev-value");
    let esc = fix.boot_dir().join("esc-flag");

    // 1. Active-low idle ('1') -> WOULD_CHAINLOAD.
    fs::write(&rev, "1\n").unwrap();
    let mut plat = platform_with_files(&rev, &esc);
    assert!(matches!(
        dry_run(&fix.bundle_path, &mut plat),
        DryRunOutcome::WouldChainload { .. }
    ));

    // 2. Reverse engaged ('0') -> ReverseEngaged (exit 13).
    fs::write(&rev, "0\n").unwrap();
    assert!(matches!(
        dry_run(&fix.bundle_path, &mut plat),
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::ReverseEngaged,
            ..
        }
    ));

    // 3. Missing explicit GPIO -> ReverseProbeFailed (FMVSS 111 fail-closed, exit 13).
    fs::remove_file(&rev).unwrap();
    assert!(matches!(
        dry_run(&fix.bundle_path, &mut plat),
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::ReverseProbeFailed(_),
            ..
        }
    ));

    // 4. `defer_on_reverse = false` skips Reverse check cleanly.
    let fix_off = Fixture::create(
        "reverse-disabled",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: false,
            escape_hatch: EscapeHatch::HoldBack,
        },
    );
    assert!(matches!(
        dry_run(&fix_off.bundle_path, &mut plat),
        DryRunOutcome::WouldChainload { .. }
    ));
}

#[test]
fn dry_run_enforces_escape_hatch_flag_and_none_opt_out() {
    let fix = Fixture::create("escape-hatch", SafetyPolicy::default());
    let rev = fix.boot_dir().join("rev-value");
    let esc = fix.boot_dir().join("esc-flag");
    fs::write(&rev, "1\n").unwrap();
    fs::write(&esc, "1").unwrap();

    let mut plat = platform_with_files(&rev, &esc);
    assert!(matches!(
        dry_run(&fix.bundle_path, &mut plat),
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::EscapeHatchTriggered(EscapeHatch::HoldBack),
            ..
        }
    ));

    let fix_none = Fixture::create(
        "escape-none",
        SafetyPolicy {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::None,
        },
    );
    assert!(matches!(
        dry_run(&fix_none.bundle_path, &mut plat),
        DryRunOutcome::WouldChainload { .. }
    ));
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
fn mzd_bundle_verify_load_tamper_and_retired_cli_flag() {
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
    let rev = dir.path().join("rev");
    let esc = dir.path().join("esc");
    fs::write(&rev, "1\n").unwrap();
    let mut plat = platform_with_files(&rev, &esc);
    assert!(matches!(
        dry_run(&bad_mzd, &mut plat),
        DryRunOutcome::WouldFallthrough {
            reason: FallthroughReason::Integrity(VerifyError::Bundle { .. }),
            ..
        }
    ));

    // Missing `.mzd` fails closed with BundleOpen (rc=10).
    assert!(matches!(
        dry_run(&dir.path().join("missing.mzd"), &mut plat),
        DryRunOutcome::WouldFallthrough { ref reason, .. } if reason.exit_code() == 10
    ));

    // CLI rejects retired `--boot-dir` flag cleanly (exit 1).
    let cli_retired = Command::new(env!("CARGO_BIN_EXE_mzd-carrier"))
        .args(["verify", "--boot-dir", dir.path().to_str().unwrap()])
        .output()
        .expect("run retired --boot-dir");
    assert_eq!(cli_retired.status.code(), Some(1));
}
