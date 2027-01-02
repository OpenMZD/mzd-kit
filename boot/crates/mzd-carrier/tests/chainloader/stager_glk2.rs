// SPDX-License-Identifier: GPL-3.0-or-later
//! `stager_glk2` integration tests for `mzd-carrier`.

use crate::common::{
    MockPlatform, MockStagingRegion, MzdFixtureSpec, PlatformEvent, TempDir,
    build_synthetic_fdt_v17, minimal_valid_fdt_with_chosen_bootargs, reference_c_fnv1a_words,
    synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes, synthetic_initramfs_bytes,
    synthetic_kexec_bytes, synthetic_zimage_bytes, synthetic_zimage_with_end_header,
    write_test_mzd_bundle,
};
use mzd_carrier::manifest::{EscapeHatch, KexecMode, PayloadKind};
use mzd_carrier::platform::PlatformError;
use mzd_carrier::sha256::Sha256;
use mzd_carrier::stager::{GLK2_MAGIC, MAX_STAGED_JUMP_MODULE_BYTES, ZIMAGE_MAGIC, align_up_32};
use mzd_carrier::verify::{
    FDT_MAGIC, MAX_DTB_BYTES, UIMAGE_MAGIC_BE, VerifyError, verify_mzd_streaming,
};
use mzd_carrier::{BootOutcome, FallthroughReason, execute_boot};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn staged_kexec_end_to_end_verifies_glkx_header_fnv1a_and_appended_dtb() {
    let out = TempDir::new("staged-e2e-out");

    let kexec_bytes = synthetic_kexec_bytes(b"JUMP5K");
    let kernel_bytes = synthetic_zimage_with_end_header(8195, b"");
    let mut dtb_bytes = FDT_MAGIC.to_vec();
    dtb_bytes.extend_from_slice(&[0x5a; 1025]); // 1029 bytes (len % 4 == 1)

    let bundle_path = out.path().join("staged-kodo.mzd");
    let manifest = write_test_mzd_bundle(
        &bundle_path,
        &MzdFixtureSpec::new(
            "Greenlight Staged Kodo",
            Some(&kexec_bytes),
            &kernel_bytes,
            &dtb_bytes,
            None,
        ),
    );
    assert_eq!(manifest.kexec_mode, KexecMode::Staged);

    let mut expected_combined = Vec::new();
    expected_combined.extend_from_slice(&kernel_bytes);
    expected_combined.extend_from_slice(&dtb_bytes);
    let expected_fnv = reference_c_fnv1a_words(&expected_combined);

    let mut mock = MockPlatform::default();
    let outcome = execute_boot(&bundle_path, "", &mut mock);
    match outcome {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => {
            assert_eq!(st.payload_bytes, expected_combined.len());
            assert_eq!(st.fnv1a, expected_fnv);
            assert!(!st.replaced_embedded_dtb);
        }
        other => panic!("expected Chainloaded with staged_summary, got {other:?}"),
    }

    let expected_kexec_sha = Sha256::hash_bytes(&kexec_bytes);
    assert_eq!(
        mock.events,
        vec![
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::CheckReverse,
            PlatformEvent::CheckEscapeHatch(EscapeHatch::HoldBack),
            PlatformEvent::QuiesceStorage,
            PlatformEvent::StageKernelCachedV2 {
                payload_bytes: expected_combined.len(),
                fnv1a: expected_fnv,
                in_place_boot: false,
            },
            PlatformEvent::CheckReverse,
            PlatformEvent::KexecLoadModule {
                module_len: kexec_bytes.len(),
                module_sha256: expected_kexec_sha,
            },
        ]
    );

    // Inspect exact 32-byte GLK2 descriptor layout matching oc_kexec_jump.c!
    let ddr3 = mock.mock_ddr3.as_ref().expect("mock DDR3 populated");
    let hdr = ddr3.header_v2();
    assert_eq!(
        [hdr[0], hdr[1], hdr[2], hdr[3]],
        [
            GLK2_MAGIC,
            expected_combined.len() as u32,
            expected_fnv,
            ZIMAGE_MAGIC,
        ]
    );
    let mut padded = expected_combined.clone();
    padded.resize(align_up_32(padded.len()).unwrap(), 0);
    assert_eq!(
        mock.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        padded.as_slice()
    );
}

#[test]
fn staged_kexec_splices_authoritative_dtb_when_kernel_has_old_appended_dtb() {
    let out = TempDir::new("staged-splice-out");

    let mut old_dtb = FDT_MAGIC.to_vec();
    old_dtb.extend_from_slice(b"STALE-OLD-DTB-PAYLOAD".repeat(32).as_slice());
    let mut new_dtb = FDT_MAGIC.to_vec();
    new_dtb.extend_from_slice(b"FRESH-MANIFEST-DTB-PAYLOAD".repeat(48).as_slice());

    let pure_zimage_len = 8192;
    let kernel_with_old_dtb = synthetic_zimage_with_end_header(pure_zimage_len, &old_dtb);
    let ko = synthetic_glk2_jump_module_bytes(b"JUMP");
    let bundle_path = out.path().join("splice.mzd");
    write_test_mzd_bundle(
        &bundle_path,
        &MzdFixtureSpec::new(
            "Splice Test",
            Some(&ko),
            &kernel_with_old_dtb,
            &new_dtb,
            None,
        ),
    );

    let mut mock = MockPlatform::default();
    let out_boot = execute_boot(&bundle_path, "", &mut mock);
    let st = match out_boot {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => st,
        other => panic!("expected staged chainload, got {other:?}"),
    };
    assert!(st.replaced_embedded_dtb);
    assert!(st.cached_v2);
    assert_eq!(st.payload_bytes, pure_zimage_len + new_dtb.len());

    let mut expected = kernel_with_old_dtb[..pure_zimage_len].to_vec();
    expected.extend_from_slice(&new_dtb);
    let expected_fnv = reference_c_fnv1a_words(&expected);
    let mut padded = expected.clone();
    padded.resize(align_up_32(padded.len()).unwrap(), 0);
    assert_eq!(
        mock.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        padded.as_slice()
    );
    assert_eq!(
        mock.mock_ddr3.as_ref().unwrap().header_v2()[2],
        expected_fnv
    );
}

#[test]
fn staged_kexec_staging_err_late_reverse_and_kexec_err_clear_glk2_and_restore_storage() {
    let make_staged = |tag: &str| {
        let out = TempDir::new(&format!("{tag}-out"));
        let ko = synthetic_glk2_jump_module_bytes(b"JUMP");
        let kern = synthetic_zimage_with_end_header(8192, b"");
        let dtb = synthetic_dtb_bytes(b"DTB");
        let ir = synthetic_initramfs_bytes(b"INIT");
        let bundle = out.path().join("fault.mzd");
        write_test_mzd_bundle(
            &bundle,
            &MzdFixtureSpec::new(
                "Staged Fault Test",
                Some(&ko),
                &kern,
                &dtb,
                Some(("os/initramfs.cpio.gz", &ir)),
            ),
        );
        (out, bundle)
    };

    // 1. GLK2 staging error -> KernelStagingFailed (exit 15), GLK2 cleared, storage restored, no kexec!
    let (_out1, b1) = make_staged("stage-err");
    let mut mock1 = MockPlatform {
        stage_result: Some(Err(PlatformError::KernelStaging("mmap failed".into()))),
        ..MockPlatform::default()
    };
    let r1 = execute_boot(&b1, "", &mut mock1);
    assert!(matches!(
        r1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(_)
        }
    ));
    assert!(mock1.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(mock1.events.contains(&PlatformEvent::RestoreStorage));
    assert!(mock1.last_kexec_bytes.is_none());

    // 2. Late Reverse immediately AFTER staging -> GLK2 wiped, payload unpinned, storage restored, no kexec!
    let (_out2, b2) = make_staged("staged-late-rev");
    let mut mock2 = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::default()
    };
    let r2 = execute_boot(&b2, "", &mut mock2);
    assert!(matches!(
        r2,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(mock2.mock_ddr3.as_ref().unwrap().header_v2(), [0; 8]);
    assert!(mock2.mock_pinned_v2_payload.is_none());
    assert_eq!(
        mock2
            .events
            .iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            PlatformEvent::RestoreStorage,
            PlatformEvent::ClearStagedKernel,
            PlatformEvent::CheckReverse,
        ]
    );
    assert!(mock2.last_kexec_bytes.is_none());

    // 3. SYS_init_module failure after staging -> GLK2 wiped, payload unpinned, and storage restored!
    let (_out3, b3) = make_staged("staged-kexec-err");
    let mut mock3 = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("EIO".into())),
        ..MockPlatform::default()
    };
    let r3 = execute_boot(&b3, "", &mut mock3);
    assert!(matches!(
        r3,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    assert_eq!(mock3.mock_ddr3.as_ref().unwrap().header_v2(), [0; 8]);
    assert!(mock3.mock_pinned_v2_payload.is_none());
    assert_eq!(
        mock3
            .events
            .iter()
            .rev()
            .take(2)
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            PlatformEvent::RestoreStorage,
            PlatformEvent::ClearStagedKernel,
        ]
    );
}

#[test]
fn staged_jump_module_cap_and_arm_zimage_requirement_enforced() {
    let dir = TempDir::new("staged-caps");
    let kern = synthetic_zimage_bytes(b"OK-K");
    let dtb = synthetic_dtb_bytes(b"OK-D");

    // 1. Staged mode jump .ko exceeding 512 KiB is rejected BEFORE Step 5!
    let mut big_ko = vec![0u8; (MAX_STAGED_JUMP_MODULE_BYTES as usize) + 1];
    big_ko[0..4].copy_from_slice(&mzd_carrier::verify::ELF_MAGIC);
    let b_cap = dir.path().join("big-ko.mzd");
    write_test_mzd_bundle(
        &b_cap,
        &MzdFixtureSpec::new("BigKO", Some(&big_ko), &kern, &dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_cap),
        Err(VerifyError::Bundle {
            kind: PayloadKind::KexecModule,
            ..
        })
    ));

    // 2. Staged mode rejects U-Boot uImage (oc_kexec_jump.ko requires ARM zImage magic 0x016f2818)
    let ok_ko = synthetic_glk2_jump_module_bytes(b"OK");
    let mut uimage = UIMAGE_MAGIC_BE.to_vec();
    uimage.extend_from_slice(&[0u8; 8192]);
    let b_uimg = dir.path().join("uimg.mzd");
    write_test_mzd_bundle(
        &b_uimg,
        &MzdFixtureSpec::new("UImage", Some(&ok_ko), &uimage, &dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_uimg),
        Err(VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            ..
        })
    ));
}

#[test]
fn plan_staged_payload_rejects_bad_dtb_magic_and_oversized_dtb() {
    use mzd_carrier::stager::{StageError, plan_staged_payload};

    let dir = TempDir::new("stage-plan-bounds");
    let kp = dir.path().join("zImage");
    let dp = dir.path().join("bad.dtb");
    fs::write(&kp, synthetic_zimage_with_end_header(8192, b"")).unwrap();
    fs::write(&dp, b"NOT-FDT-BYTES-123456").unwrap();

    let mut kf = fs::File::open(&kp).unwrap();
    let mut df = fs::File::open(&dp).unwrap();
    assert!(matches!(
        plan_staged_payload(&mut kf, &mut df),
        Err(StageError::InvalidZimageHeader(_))
    ));

    // Oversized DTB (> MAX_DTB_BYTES) rejected inside plan_staged_payload directly
    let dp_big = dir.path().join("big.dtb");
    let f = fs::File::create(&dp_big).unwrap();
    f.set_len(MAX_DTB_BYTES + 1).unwrap();
    drop(f);
    let mut df_big = fs::File::open(&dp_big).unwrap();
    assert!(matches!(
        plan_staged_payload(&mut kf, &mut df_big),
        Err(StageError::InvalidSize { .. })
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_glk2_rejects_high_64bit_vaddr_without_v1_fallback() {
    use mzd_carrier::platform::{ChainloadPlatform, LinuxPlatform, PlatformConfig};
    use mzd_carrier::stager::{
        HDR_MAP_BYTES, plan_staged_payload_from_slices, prepare_cached_stage_payload,
    };

    let out = TempDir::new("linux-glk2-bounds");
    let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
    let dtb_bytes = synthetic_dtb_bytes(b"LINUX-GLK2-DTB");
    let plan = plan_staged_payload_from_slices(&kernel_bytes, &dtb_bytes).unwrap();
    let prepared = prepare_cached_stage_payload(kernel_bytes, &dtb_bytes, &plan).unwrap();

    // Provide a compatible synthetic kallsyms so this test exercises the post-gate
    // 64-bit host pointer / undersized backing check rather than short-circuiting on the ABI gate.
    let proc_dir = out.path().join("proc");
    fs::create_dir_all(&proc_dir).unwrap();
    fs::write(
        proc_dir.join("kallsyms"),
        concat!(
            "80350534 T printk\n",
            "8004f3e4 T __arm_ioremap\n",
            "8004f174 T __iounmap\n",
            "801adf10 T __copy_from_user\n",
            "8004c3a4 T smp_send_stop\n",
            "8004f0d8 T setup_mm_for_reboot\n",
            "800509cc T v7_flush_kern_cache_all\n",
            "80051374 T l2x0_flush_all\n",
            "80051324 T l2x0_disable\n",
        ),
    )
    .unwrap();

    // Undersized regular backing file (< HDR_MAP_BYTES) or 64-bit host pointer fails cleanly!
    let tiny_backing = out.path().join("too-small-dev-mem.bin");
    fs::write(&tiny_backing, [0u8; 4096]).unwrap();
    let mut plat_tiny = LinuxPlatform::new(PlatformConfig {
        dev_mem_path: tiny_backing,
        dev_mem_phys_offset: 0,
        proc_dir,
        ..PlatformConfig::default()
    });
    match plat_tiny.stage_kernel_cached_v2(prepared, &plan) {
        Err(PlatformError::UnsupportedHost(_)) => {}
        Err(PlatformError::KernelStaging(msg)) => {
            assert!(
                !msg.contains("Stock kernel ABI gate"),
                "expected post-gate rejection, got ABI gate error: {msg}"
            );
        }
        other => panic!(
            "expected fail-closed GLK2 rejection on undersized backing or 64-bit host (after ABI gate), got {other:?}"
        ),
    }
    assert_eq!(HDR_MAP_BYTES, 8192);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_glk2_refuses_incompatible_kallsyms_with_zero_dev_mem_writes() {
    use mzd_carrier::platform::{ChainloadPlatform, LinuxPlatform, PlatformConfig};
    use mzd_carrier::stager::{
        HDR_MAP_BYTES, plan_staged_payload_from_slices, prepare_cached_stage_payload,
    };

    let out = TempDir::new("linux-glk2-kallsyms-gate");
    let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
    let dtb_bytes = synthetic_dtb_bytes(b"LINUX-GLK2-KALLSYMS");
    let plan = plan_staged_payload_from_slices(&kernel_bytes, &dtb_bytes).unwrap();
    let prepared = prepare_cached_stage_payload(kernel_bytes, &dtb_bytes, &plan).unwrap();

    let dev_mem_backing = out.path().join("dev-mem-8k.bin");
    let sentinel = vec![0xA5u8; HDR_MAP_BYTES];
    fs::write(&dev_mem_backing, &sentinel).unwrap();

    let proc_dir = out.path().join("proc");
    fs::create_dir_all(&proc_dir).unwrap();
    fs::write(proc_dir.join("kallsyms"), "80340000 T printk\n").unwrap();

    let mut plat = LinuxPlatform::new(PlatformConfig {
        dev_mem_path: dev_mem_backing.clone(),
        dev_mem_phys_offset: 0,
        proc_dir,
        ..PlatformConfig::default()
    });
    let err = plat
        .stage_kernel_cached_v2(prepared, &plan)
        .expect_err("incompatible kallsyms must fail closed before /dev/mem mapping");
    assert!(
        matches!(&err, PlatformError::KernelStaging(msg) if msg.contains("Stock kernel ABI gate")),
        "expected Stock kernel ABI gate error, got {err:?}"
    );
    assert_eq!(
        fs::read(&dev_mem_backing).unwrap(),
        sentinel,
        "dev_mem_path must have 0 bytes modified when Stock kernel ABI gate refuses"
    );
}

fn assert_external_initramfs_staged_payload(
    mock: &MockPlatform,
    st: &mzd_carrier::StagedSummary,
    kernel_bytes: &[u8],
    initramfs_bytes: &[u8],
    in_place_flag: bool,
    expected_load_base: u32,
) {
    use mzd_boot_kexec::fdt::{read_chosen_bootargs, read_chosen_u32};
    use mzd_carrier::{GLK2_INITRD_HEADROOM_BYTES, align_up_4096};

    assert_eq!(st.in_place_boot, in_place_flag);
    let pure_zimage_len = kernel_bytes.len();
    let raw = mock
        .mock_pinned_v2_payload
        .as_ref()
        .expect("pinned GLK2 payload")
        .as_bytes();
    assert_eq!(raw.len(), st.payload_aligned_bytes);
    assert_eq!(&raw[..pure_zimage_len], kernel_bytes);

    // Extract patched appended DTB directly from staged buffer and verify /chosen!
    let dtb_slice = &raw[pure_zimage_len..];
    assert_eq!(&dtb_slice[..4], &FDT_MAGIC);
    let dtb_tot = u32::from_be_bytes(dtb_slice[4..8].try_into().unwrap()) as usize;
    let staged_dtb = &dtb_slice[..dtb_tot];
    let got_start = read_chosen_u32(staged_dtb, "linux,initrd-start")
        .unwrap()
        .expect("linux,initrd-start");
    let got_end = read_chosen_u32(staged_dtb, "linux,initrd-end")
        .unwrap()
        .expect("linux,initrd-end");
    let got_bootargs = read_chosen_bootargs(staged_dtb)
        .unwrap()
        .expect("patched bootargs present");
    assert!(got_bootargs.contains("mzd_boot.stock_pid1=1"));

    let expected_off =
        align_up_4096(pure_zimage_len + dtb_tot + GLK2_INITRD_HEADROOM_BYTES).unwrap();
    assert_eq!(got_start, expected_load_base + expected_off as u32);
    assert_eq!(got_end, got_start + initramfs_bytes.len() as u32);
    assert_eq!(
        &raw[expected_off..expected_off + initramfs_bytes.len()],
        initramfs_bytes,
        "staged initramfs bytes must match verified archive byte-for-byte"
    );
    // Headroom gap between DTB end and initrd start must be zeroed.
    assert!(
        raw[pure_zimage_len + dtb_tot..expected_off]
            .iter()
            .all(|&b| b == 0)
    );
    // FNV-1a checksum must match oc_kexec_jump.c word-for-word over the full buffer!
    assert_eq!(st.fnv1a, reference_c_fnv1a_words(&raw[..st.payload_bytes]));
}

fn assert_external_initramfs_fail_closed_cases(
    out_dir: &std::path::Path,
    bundle_path: &std::path::Path,
    kexec_bytes: &[u8],
    kernel_bytes: &[u8],
    dtb_bytes: &[u8],
    initramfs_bytes: &[u8],
) {
    use mzd_carrier::IbcEmuMode;
    use mzd_carrier::sha256::Digest;

    // 2. --ibc-emu with external initramfs MUST fail closed BEFORE quiescing storage!
    let mut mock_ibc = MockPlatform {
        ibc_emu_mode: IbcEmuMode::Standard,
        ..MockPlatform::default()
    };
    let ibc_out = execute_boot(bundle_path, "", &mut mock_ibc);
    assert!(matches!(
        ibc_out,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(ref msg)
        } if msg.contains("external manifest.initramfs")
    ));

    // 3. Tampered or empty initramfs MUST fail closed in execute_boot too!
    let bad_bundle = out_dir.join("bad-ir.mzd");
    let mut bad_spec = MzdFixtureSpec::new(
        "TamperedIR",
        Some(kexec_bytes),
        kernel_bytes,
        dtb_bytes,
        Some(("os/initramfs.cpio.zst", initramfs_bytes)),
    );
    bad_spec.initramfs_sha_override = Some(Digest([0xee; 32]));
    write_test_mzd_bundle(&bad_bundle, &bad_spec);

    let mut mock_bad = MockPlatform::default();
    assert!(matches!(
        execute_boot(&bad_bundle, "", &mut mock_bad),
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::Integrity(VerifyError::HashMismatch {
                kind: PayloadKind::Initramfs,
                ..
            })
        }
    ));

    let empty_bundle = out_dir.join("empty-ir.mzd");
    write_test_mzd_bundle(
        &empty_bundle,
        &MzdFixtureSpec::new(
            "EmptyIR",
            Some(kexec_bytes),
            kernel_bytes,
            dtb_bytes,
            Some(("os/initramfs.cpio.zst", b"")),
        ),
    );
    let mut mock_empty = MockPlatform::default();
    let out_empty = execute_boot(&empty_bundle, "", &mut mock_empty);
    assert!(
        matches!(
            out_empty,
            BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(VerifyError::EmptyPayload {
                    kind: PayloadKind::Initramfs,
                    ..
                })
            }
        ),
        "expected fail-closed empty initramfs rejection, got {out_empty:?}"
    );
}

#[test]
fn staged_execute_boot_verifies_and_stages_external_initramfs_in_glk2() {
    use mzd_carrier::{
        GLKX_DTB_R2_ABI_MARKER, GLKX_IBC_EMU_ABI_MARKER, PHYS_LEGACY_ZIMAGE, PHYS_STAGING,
        module_supports_glk2_dtb_r2,
    };

    for (in_place_flag, expected_load_base) in [
        (true, PHYS_STAGING as u32),
        (false, PHYS_LEGACY_ZIMAGE as u32),
    ] {
        let out = TempDir::new(if in_place_flag {
            "staged-ext-ir-inplace-out"
        } else {
            "staged-ext-ir-legacy-out"
        });

        let mut kexec_bytes = synthetic_glk2_jump_module_bytes(b"JUMP-EXT-IR");
        kexec_bytes.extend_from_slice(GLKX_DTB_R2_ABI_MARKER);
        kexec_bytes.extend_from_slice(GLKX_IBC_EMU_ABI_MARKER);
        assert!(module_supports_glk2_dtb_r2(&kexec_bytes));

        let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
        let dtb_bytes = build_synthetic_fdt_v17(in_place_flag, false, false);
        let initramfs_bytes = b"\x28\xb5\x2f\xfdZSTD-FASTBOOT-INITRAMFS-PAYLOAD".repeat(256);

        let bundle_path = out.path().join("fastboot-ext-ir.mzd");
        write_test_mzd_bundle(
            &bundle_path,
            &MzdFixtureSpec::new(
                "FastBoot Separate Initrd",
                Some(&kexec_bytes),
                &kernel_bytes,
                &dtb_bytes,
                Some(("os/initramfs.cpio.zst", &initramfs_bytes)),
            ),
        );

        let mut mock = MockPlatform {
            extra_cmdline: Some("mzd_boot.stock_pid1=1".to_string()),
            ..MockPlatform::default()
        };
        match execute_boot(&bundle_path, "", &mut mock) {
            BootOutcome::Chainloaded {
                report,
                staged_summary: Some(st),
                ..
            } => {
                assert_eq!(report.payloads.len(), 4);
                assert!(
                    report
                        .payloads
                        .iter()
                        .any(|p| p.kind == PayloadKind::Initramfs),
                    "external initramfs MUST be SHA-256 verified and reported"
                );
                assert_external_initramfs_staged_payload(
                    &mock,
                    &st,
                    &kernel_bytes,
                    &initramfs_bytes,
                    in_place_flag,
                    expected_load_base,
                );
            }
            other => panic!("expected Staged Chainloaded with external initramfs, got {other:?}"),
        }

        assert_external_initramfs_fail_closed_cases(
            out.path(),
            &bundle_path,
            &kexec_bytes,
            &kernel_bytes,
            &dtb_bytes,
            &initramfs_bytes,
        );
    }
}

#[test]
fn glk2_prepare_cached_payload_handles_all_unaligned_seams_and_splices_dtb() {
    use mzd_carrier::{
        plan_staged_payload_from_slices, prepare_cached_stage_payload, write_glk2_handoff_header,
    };

    // Exercise every (kernel_staged_len % 4, dtb_len % 4) seam combination + appended DTB splice!
    for k_mod in 0usize..4 {
        for d_mod in 0usize..4 {
            let pure_z_len = 4096 + k_mod;
            let mut old_dtb = FDT_MAGIC.to_vec();
            old_dtb.extend_from_slice(&[0xaa; 37]);
            let kernel = synthetic_zimage_with_end_header(pure_z_len, &old_dtb);

            let mut dtb = FDT_MAGIC.to_vec();
            let extra = 200 + d_mod;
            for i in 0..extra {
                dtb.push((i.wrapping_mul(31) ^ 0x5a) as u8);
            }

            let plan = plan_staged_payload_from_slices(&kernel, &dtb).unwrap();
            assert!(plan.replaced_embedded_dtb);
            assert_eq!(plan.kernel_staged_len, pure_z_len);
            assert_eq!(plan.payload_bytes, pure_z_len + dtb.len());

            let prepared = prepare_cached_stage_payload(kernel.clone(), &dtb, &plan)
                .expect("unaligned seam GLK2 preparation must succeed");
            let mut region = MockStagingRegion::for_header();
            let summary = write_glk2_handoff_header(
                &mut region,
                &plan,
                prepared.fnv1a,
                0x1000_4000,
                prepared.in_place_boot,
                1234,
            )
            .expect("write GLK2 header");

            let mut expected = kernel[..pure_z_len].to_vec();
            expected.extend_from_slice(&dtb);
            let expected_fnv = reference_c_fnv1a_words(&expected);
            assert_eq!(summary.fnv1a, expected_fnv);
            assert_eq!(
                &prepared.buffer.as_bytes()[..expected.len()],
                expected.as_slice()
            );
            let hdr = region.header_v2();
            assert_eq!(
                [hdr[0], hdr[1], hdr[2], hdr[3]],
                [
                    GLK2_MAGIC,
                    expected.len() as u32,
                    expected_fnv,
                    ZIMAGE_MAGIC
                ]
            );
        }
    }
}

#[test]
fn dtb_chosen_property_walker_handles_valid_missing_wrong_node_and_malformed_fdt() {
    use mzd_carrier::{DTB_INPLACE_ZRELADDR_PROP, dtb_has_chosen_property};

    let with_chosen = build_synthetic_fdt_v17(true, false, false);
    assert!(dtb_has_chosen_property(
        &with_chosen,
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(dtb_has_chosen_property(&with_chosen, "bootargs"));
    assert!(!dtb_has_chosen_property(&with_chosen, "nonexistent,prop"));

    let missing = build_synthetic_fdt_v17(false, false, false);
    assert!(!dtb_has_chosen_property(
        &missing,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    // Must NOT match property placed on a sibling node (/other) or deeper subnode (/chosen/sub)!
    let wrong_node = build_synthetic_fdt_v17(false, true, false);
    assert!(!dtb_has_chosen_property(
        &wrong_node,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    let subnode_only = build_synthetic_fdt_v17(false, false, true);
    assert!(!dtb_has_chosen_property(
        &subnode_only,
        DTB_INPLACE_ZRELADDR_PROP
    ));

    // Malformed / truncated / garbage DTBs must fail closed (false, never panic).
    assert!(!dtb_has_chosen_property(&[], DTB_INPLACE_ZRELADDR_PROP));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..20],
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..with_chosen.len() - 5],
        DTB_INPLACE_ZRELADDR_PROP
    ));
    let mut bad_magic = with_chosen.clone();
    bad_magic[0] = 0x00;
    assert!(!dtb_has_chosen_property(
        &bad_magic,
        DTB_INPLACE_ZRELADDR_PROP
    ));
}

fn run_glk2_staging_case(
    prefix: &str,
    ko: &[u8],
    kernel_with_stale_dtb: &[u8],
    dtb: &[u8],
    _initramfs: &[u8],
) -> (BootOutcome, MockPlatform) {
    let out_dir = TempDir::new(prefix);
    let bundle = out_dir.path().join("glk2.mzd");
    write_test_mzd_bundle(
        &bundle,
        &MzdFixtureSpec::new(
            "Greenlight OS v1.1",
            Some(ko),
            kernel_with_stale_dtb,
            dtb,
            None,
        ),
    );
    let mut plat = MockPlatform::default();
    let outcome = execute_boot(&bundle, "", &mut plat);
    (outcome, plat)
}

fn assert_glk2_inplace_header_and_payload(
    summary1: &mzd_carrier::StagedSummary,
    plat1: &MockPlatform,
    expected_payload_len: usize,
    expected_fnv: u32,
    expected_buf: &[u8],
) {
    use mzd_carrier::{GLKX_FLAG_INPLACE_BOOT, compute_glk2_header_check};

    assert!(summary1.cached_v2);
    assert!(summary1.in_place_boot);
    assert!(summary1.replaced_embedded_dtb);
    assert_eq!(summary1.fnv1a, expected_fnv);
    assert_eq!(summary1.payload_bytes, expected_payload_len);
    assert!(
        plat1.v2_payload_live_at_kexec,
        "pinned GLK2 userspace payload MUST remain alive across SYS_init_module!"
    );
    assert!(plat1.events.iter().any(|e| matches!(
        e,
        PlatformEvent::StageKernelCachedV2 {
            in_place_boot: true,
            ..
        }
    )));
    let hdr1 = plat1.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(hdr1[0], GLK2_MAGIC);
    assert_eq!(hdr1[1], summary1.payload_bytes as u32);
    assert_eq!(hdr1[2], expected_fnv);
    assert_eq!(hdr1[3], ZIMAGE_MAGIC);
    assert_ne!(hdr1[4], 0);
    assert_eq!(hdr1[5], GLKX_FLAG_INPLACE_BOOT);
    assert_eq!(hdr1[6], std::process::id());
    assert_eq!(
        hdr1[7],
        compute_glk2_header_check([
            hdr1[0], hdr1[1], hdr1[2], hdr1[3], hdr1[4], hdr1[5], hdr1[6]
        ])
    );
    // Exact spliced payload bytes live in pinned userspace buffer!
    assert_eq!(
        plat1.mock_pinned_v2_payload.as_ref().unwrap().as_bytes(),
        expected_buf
    );
}

#[test]
fn glk2_cached_staging_end_to_end_inplace_and_legacy_v1_fallback() {
    use mzd_carrier::{Fnv1a32Words, module_supports_glk2_cached};

    // Build a realistic zImage with a stale appended DTB that MUST be spliced out!
    let mut pure_zimage = synthetic_zimage_bytes(b"GLK2-ZIMAGE-7.3.7-");
    let zsz = pure_zimage.len() as u32;
    pure_zimage[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    pure_zimage[0x2c..0x30].copy_from_slice(&zsz.to_le_bytes());
    let mut kernel_with_stale_dtb = pure_zimage.clone();
    kernel_with_stale_dtb.extend_from_slice(&synthetic_dtb_bytes(b"STALE-OLD-DTB"));

    let dtb_inplace = build_synthetic_fdt_v17(true, false, false);
    let dtb_legacy = build_synthetic_fdt_v17(false, false, false);
    let initramfs = synthetic_initramfs_bytes(b"GLK2-INITRAMFS");

    let ko_v2 = synthetic_glk2_jump_module_bytes(b"OC-KEXEC-JUMP-V2-");
    let ko_v1 = synthetic_kexec_bytes(b"OC-KEXEC-JUMP-V1-LEGACY");
    assert!(module_supports_glk2_cached(&ko_v2));
    assert!(!module_supports_glk2_cached(&ko_v1));

    // Compute independent expected FNV-1a over pure_zimage || dtb_inplace || zero_pad(32B)
    let mut expected_buf = pure_zimage.clone();
    expected_buf.extend_from_slice(&dtb_inplace);
    let aligned_len = align_up_32(expected_buf.len()).unwrap();
    expected_buf.resize(aligned_len, 0);
    let mut expected_fnv = Fnv1a32Words::new();
    for chunk in expected_buf.as_chunks::<4>().0 {
        expected_fnv.update_word(u32::from_le_bytes(*chunk));
    }
    let expected_fnv = expected_fnv.finalize();

    // Case 1: v2 GLK2 module + FDT with /chosen/greenlight,inplace-zreladdr -> cached_v2=true, inplace=true!
    let (out1, plat1) = run_glk2_staging_case(
        "glk2-inplace",
        &ko_v2,
        &kernel_with_stale_dtb,
        &dtb_inplace,
        &initramfs,
    );
    let summary1 = match out1 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded with StagedSummary, got {other:?}"),
    };
    assert_glk2_inplace_header_and_payload(
        &summary1,
        &plat1,
        pure_zimage.len() + dtb_inplace.len(),
        expected_fnv,
        &expected_buf,
    );

    // Case 2: v2 GLK2 module + older DTB without greenlight,inplace-zreladdr -> cached_v2=true, inplace=false!
    let (out2, plat2) = run_glk2_staging_case(
        "glk2-no-inplace",
        &ko_v2,
        &kernel_with_stale_dtb,
        &dtb_legacy,
        &initramfs,
    );
    let summary2 = match out2 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded, got {other:?}"),
    };
    assert!(summary2.cached_v2);
    assert!(!summary2.in_place_boot);
    let hdr2 = plat2.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(hdr2[0], GLK2_MAGIC);
    assert_eq!(
        hdr2[5], 0,
        "GLKX_FLAG_INPLACE_BOOT must NOT be set on legacy DTB"
    );

    // Case 3: GLK2 is now the ONLY staging path even if a synthetic test .ko omits glkx_abi=v2_cached\0
    let (out3, plat3) = run_glk2_staging_case(
        "glk2-unmarked-ko",
        &ko_v1,
        &kernel_with_stale_dtb,
        &dtb_inplace,
        &initramfs,
    );
    let summary3 = match out3 {
        BootOutcome::Chainloaded {
            staged_summary: Some(s),
            ..
        } => s,
        other => panic!("expected Chainloaded, got {other:?}"),
    };
    assert!(summary3.cached_v2);
    assert!(summary3.in_place_boot);
    assert_eq!(plat3.mock_ddr3.as_ref().unwrap().header_v2()[0], GLK2_MAGIC);
    assert!(
        plat3
            .events
            .iter()
            .any(|e| matches!(e, PlatformEvent::StageKernelCachedV2 { .. }))
    );
}

#[test]
fn glk2_cached_staging_rollback_clears_header_and_unpins_payload() {
    let make_boot_bundle = |prefix: &str| -> (TempDir, PathBuf) {
        let out_dir = TempDir::new(prefix);
        let ko = synthetic_glk2_jump_module_bytes(b"GLK2-ROLLBACK");
        let kern = synthetic_zimage_bytes(b"GLK2-ROLLBACK-K");
        let dtb = build_synthetic_fdt_v17(true, false, false);
        let ir = synthetic_initramfs_bytes(b"GLK2-ROLLBACK-I");
        let bundle = out_dir.path().join("rollback.mzd");
        write_test_mzd_bundle(
            &bundle,
            &MzdFixtureSpec::new(
                "Greenlight Rollback",
                Some(&ko),
                &kern,
                &dtb,
                Some(("os/initramfs.cpio.gz", &ir)),
            ),
        );
        (out_dir, bundle)
    };

    // 1. Late Reverse right after GLK2 staging
    let (_dir1, b1) = make_boot_bundle("glk2-late-rev");
    let mut plat1 = MockPlatform {
        reverse_sequence: VecDeque::from([Ok(false), Ok(false), Ok(true)]),
        ..MockPlatform::default()
    };
    let res1 = execute_boot(&b1, "", &mut plat1);
    assert!(matches!(
        res1,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::ReverseEngaged
        }
    ));
    assert_eq!(plat1.mock_ddr3.as_ref().unwrap().header_v2(), [0u32; 8]);
    assert!(plat1.mock_pinned_v2_payload.is_none());
    assert!(plat1.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(plat1.events.contains(&PlatformEvent::RestoreStorage));

    // 2. SYS_init_module failure
    let (_dir2, b2) = make_boot_bundle("glk2-kexec-err");
    let mut plat2 = MockPlatform {
        kexec_result: Err(PlatformError::KexecFailed("simulated EFAULT".to_string())),
        ..MockPlatform::default()
    };
    let res2 = execute_boot(&b2, "", &mut plat2);
    assert!(matches!(
        res2,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(_)
        }
    ));
    assert!(plat2.v2_payload_live_at_kexec);
    assert_eq!(plat2.mock_ddr3.as_ref().unwrap().header_v2(), [0u32; 8]);
    assert!(plat2.mock_pinned_v2_payload.is_none());
    assert!(plat2.events.contains(&PlatformEvent::ClearStagedKernel));
    assert!(plat2.events.contains(&PlatformEvent::RestoreStorage));
}

fn assert_ibc_emu_flag_validation_and_descriptor() {
    use mzd_carrier::{
        GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU, GLKX_FLAG_INPLACE_BOOT, IbcEmuMode,
        MAX_IBC_EMU_PAYLOAD_BYTES, StageError, StagedPayloadPlan, compute_glk2_header_check,
        resolve_glk2_flags, validate_glk2_flags, write_glk2_handoff_header_with_flags,
    };

    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::Disabled),
        GLKX_FLAG_INPLACE_BOOT
    );
    assert_eq!(resolve_glk2_flags(false, IbcEmuMode::Disabled), 0);
    // IBC emulation strictly clears INPLACE_BOOT even when DTB supports in-place!
    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::Standard),
        GLKX_FLAG_IBC_EMU
    );
    assert_eq!(
        resolve_glk2_flags(true, IbcEmuMode::ColdGpio),
        GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO
    );

    assert!(validate_glk2_flags(GLKX_FLAG_IBC_EMU, 17 * 1024 * 1024).is_ok());
    assert!(
        validate_glk2_flags(
            GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
            17 * 1024 * 1024
        )
        .is_ok()
    );
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_INPLACE_BOOT | GLKX_FLAG_IBC_EMU, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_IBC_COLD_GPIO, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(0x80, 4096),
        Err(StageError::IntegrityMismatch(_))
    ));
    assert!(matches!(
        validate_glk2_flags(GLKX_FLAG_IBC_EMU, MAX_IBC_EMU_PAYLOAD_BYTES + 32),
        Err(StageError::InvalidSize { .. })
    ));

    // Direct descriptor write with IBC_EMU | IBC_COLD_GPIO
    let mut region = MockStagingRegion::for_header();
    let plan = StagedPayloadPlan {
        kernel_staged_len: 4096,
        kernel_file_len: 4096,
        replaced_embedded_dtb: false,
        dtb_len: 64,
        initrd_offset: None,
        initrd_len: 0,
        payload_bytes: 4160,
        payload_aligned_bytes: 4160,
    };
    let summary = write_glk2_handoff_header_with_flags(
        &mut region,
        &plan,
        0x1234_5678,
        0x1000_4000,
        GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
        4242,
    )
    .expect("write IBC_EMU descriptor");
    assert!(!summary.in_place_boot);
    assert_eq!(summary.flags, GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
    let hdr = region.header_v2();
    assert_eq!(hdr[0], GLK2_MAGIC);
    assert_eq!(hdr[5], GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
    assert_eq!(
        hdr[7],
        compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
    );
}

fn write_ibc_emu_bundle(
    dir: &std::path::Path,
    filename: &str,
    name: &str,
    ko: &[u8],
    zimg: &[u8],
    dtb: &[u8],
) -> PathBuf {
    let path = dir.join(filename);
    write_test_mzd_bundle(&path, &MzdFixtureSpec::new(name, Some(ko), zimg, dtb, None));
    path
}

#[test]
fn ibc_emu_glk2_flags_validation_and_module_capability_gate() {
    use mzd_carrier::{
        GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU, GLKX_IBC_EMU_ABI_MARKER, GLKX_V2_ABI_MARKER,
        IbcEmuMode, module_supports_ibc_emu,
    };

    assert_ibc_emu_flag_validation_and_descriptor();

    let mut old_ko = b"\x7fELF\x01\x01\x01\x00".to_vec();
    old_ko.extend_from_slice(GLKX_V2_ABI_MARKER);
    assert!(!module_supports_ibc_emu(&old_ko));

    let zimg = synthetic_zimage_with_end_header(4096, &[]);
    let dtb = build_synthetic_fdt_v17(true, false, false);
    let old_dir = TempDir::new("ibc-emu-old-ko");
    let old_bundle = write_ibc_emu_bundle(
        old_dir.path(),
        "old-ko.mzd",
        "IBC Emu Old KO",
        &old_ko,
        &zimg,
        &dtb,
    );

    let mut plat_old = MockPlatform {
        ibc_emu_mode: IbcEmuMode::Standard,
        ..MockPlatform::default()
    };
    let out_old = execute_boot(&old_bundle, "", &mut plat_old);
    assert!(matches!(
        out_old,
        BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(ref msg)
        } if msg.contains("glkx_ibc_emu=1")
    ));
    assert!(!old_dir.path().join("cmu-boot.state").exists());
    assert!(plat_old.last_kexec_bytes.is_none());

    let mut new_ko = old_ko;
    new_ko.extend_from_slice(GLKX_IBC_EMU_ABI_MARKER);
    assert!(module_supports_ibc_emu(&new_ko));
    let new_bundle = write_ibc_emu_bundle(
        old_dir.path(),
        "new-ko.mzd",
        "IBC Emu New KO",
        &new_ko,
        &zimg,
        &dtb,
    );

    let mut plat_new = MockPlatform {
        ibc_emu_mode: IbcEmuMode::ColdGpio,
        ..MockPlatform::default()
    };
    let out_new = execute_boot(&new_bundle, "", &mut plat_new);
    match out_new {
        BootOutcome::Chainloaded {
            staged_summary: Some(st),
            ..
        } => {
            assert!(!st.in_place_boot, "IBC_EMU must override INPLACE_BOOT");
            assert_eq!(st.flags, GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);
        }
        other => panic!("expected Chainloaded with IBC_EMU summary, got {other:?}"),
    }
    let ddr_hdr = plat_new.mock_ddr3.as_ref().unwrap().header_v2();
    assert_eq!(ddr_hdr[5], GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO);

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let bad_cli = Command::new(bin)
        .args([
            "dry-run",
            "--bundle",
            new_bundle.to_str().unwrap(),
            "--ibc-cold-gpio",
        ])
        .output()
        .expect("run cli");
    assert_eq!(bad_cli.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_cli.stderr).contains("--ibc-emu"));
}

#[test]
fn p1_2_carrier_extra_cmdline_patches_staged_dtb_bootargs_in_ram() {
    let dir = TempDir::new("carrier-extra-cmdline");

    let dtb = mzd_boot_kexec::fdt::patch_fdt_chosen(
        &minimal_valid_fdt_with_chosen_bootargs("console=ttymxc1,115200 greenlight.direct_ibc=1"),
        &[],
        None,
    )
    .expect("valid test DTB");
    let mut kern = vec![0u8; 8192];
    kern[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
    kern[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    let klen = kern.len() as u32;
    kern[0x2c..0x30].copy_from_slice(&klen.to_le_bytes());
    let mut kmod = vec![0x7fu8, b'E', b'L', b'F'];
    kmod.extend_from_slice(b"glkx_abi=v2_cached\0");
    kmod.resize(256, 0);

    let bundle = dir.path().join("extra-cmdline.mzd");
    write_test_mzd_bundle(
        &bundle,
        &MzdFixtureSpec {
            safety: mzd_carrier::manifest::SafetyPolicy {
                max_unsettled_boots: 3,
                defer_on_reverse: true,
                escape_hatch: EscapeHatch::None,
            },
            ..MzdFixtureSpec::new("TestOS", Some(&kmod), &kern, &dtb, None)
        },
    );

    let mut plat = MockPlatform {
        extra_cmdline: Some("mzd_boot.stock_pid1=1".to_string()),
        ..MockPlatform::default()
    };
    let outcome = execute_boot(&bundle, "", &mut plat);
    assert!(
        matches!(outcome, BootOutcome::Chainloaded { .. }),
        "expected Chainloaded, got {outcome:?}"
    );
    let pinned = plat
        .mock_pinned_v2_payload
        .as_ref()
        .expect("pinned staged GLK2 payload");
    let staged_dtb = &pinned.as_bytes()[kern.len()..];
    let bootargs = mzd_boot_kexec::fdt::read_chosen_bootargs(staged_dtb)
        .expect("parse patched staged DTB")
        .expect("chosen/bootargs present");
    assert!(
        bootargs.contains("mzd_boot.stock_pid1=1"),
        "got: {bootargs}"
    );
}
