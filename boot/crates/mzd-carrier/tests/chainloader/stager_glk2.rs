// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure `GLK2` payload staging, DTB splicing, initrd layout, and descriptor tests (zero mocks).

use crate::common::{
    MzdFixtureSpec, TempDir, build_synthetic_fdt_v17, minimal_valid_fdt_with_chosen_bootargs,
    reference_c_fnv1a_words, synthetic_dtb_bytes, synthetic_glk2_jump_module_bytes,
    synthetic_kexec_bytes, synthetic_zimage_bytes, synthetic_zimage_with_end_header,
    write_test_mzd_bundle,
};
use mzd_boot_kexec::fdt::{read_chosen_bootargs, read_chosen_u32};
use mzd_carrier::stager::{
    DTB_INPLACE_ZRELADDR_PROP, GLK2_INITRD_HEADROOM_BYTES, GLK2_MAGIC, GLKX_DTB_R2_ABI_MARKER,
    GLKX_FLAG_INPLACE_BOOT, MAX_STAGED_JUMP_MODULE_BYTES, PHYS_LEGACY_ZIMAGE, PHYS_STAGING,
    StageError, USER_VADDR_LIMIT_32, ZIMAGE_MAGIC, align_up_32, align_up_4096,
    build_glk2_handoff_header, compute_glk2_header_check, dtb_has_chosen_property,
    module_supports_glk2_cached, module_supports_glk2_dtb_r2, plan_staged_payload_from_slices,
    prepare_cached_stage_payload, prepare_cached_stage_payload_with_initramfs, resolve_glk2_flags,
    validate_glk2_flags,
};
use mzd_carrier::verify::{FDT_MAGIC, MAX_DTB_BYTES, VerifyError, verify_mzd_streaming};

#[test]
fn glk2_prepare_cached_payload_and_descriptor_handles_all_unaligned_seams_and_splices_dtb() {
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
            let flags = resolve_glk2_flags(prepared.in_place_boot);
            let (hdr, summary) =
                build_glk2_handoff_header(&plan, prepared.fnv1a, 0x1000_4000, flags, 1234)
                    .expect("build GLK2 header");

            let mut expected = kernel[..pure_z_len].to_vec();
            expected.extend_from_slice(&dtb);
            let expected_fnv = reference_c_fnv1a_words(&expected);
            assert_eq!(summary.fnv1a, expected_fnv);
            assert_eq!(
                &prepared.buffer.as_bytes()[..expected.len()],
                expected.as_slice()
            );
            assert_eq!(
                [hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]],
                [
                    GLK2_MAGIC,
                    expected.len() as u32,
                    expected_fnv,
                    ZIMAGE_MAGIC,
                    0x1000_4000,
                    0,
                    1234,
                ]
            );
            assert_eq!(
                hdr[7],
                compute_glk2_header_check([hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6]])
            );
        }
    }
}

#[test]
fn glk2_header_rejects_bad_vaddr_alignment_ceiling_and_unknown_flags() {
    let kern = synthetic_zimage_with_end_header(8192, b"");
    let dtb = build_synthetic_fdt_v17(true, false, false);
    let plan = plan_staged_payload_from_slices(&kern, &dtb).unwrap();

    assert!(build_glk2_handoff_header(&plan, 0x1234, 0, 0, 1).is_err());
    assert!(build_glk2_handoff_header(&plan, 0x1234, 0x1000_0001, 0, 1).is_err());
    assert!(build_glk2_handoff_header(&plan, 0x1234, USER_VADDR_LIMIT_32 as u32, 0, 1).is_err());
    assert!(
        build_glk2_handoff_header(&plan, 0x1234, (USER_VADDR_LIMIT_32 as u32) - 4096, 0, 1,)
            .is_err()
    );
    assert!(build_glk2_handoff_header(&plan, 0x1234, 0x1000_4000, 0x02, 1).is_err());

    let (hdr, summary) = build_glk2_handoff_header(
        &plan,
        0x1234,
        0x1000_4000,
        resolve_glk2_flags(true),
        std::process::id(),
    )
    .unwrap();
    assert!(summary.in_place_boot);
    assert_eq!(hdr[5], GLKX_FLAG_INPLACE_BOOT);
}

#[test]
fn glk2_external_initramfs_staging_patches_chosen_range_and_extra_cmdline() {
    let mut kexec_bytes = synthetic_glk2_jump_module_bytes(b"JUMP-EXT-IR");
    kexec_bytes.extend_from_slice(GLKX_DTB_R2_ABI_MARKER);
    assert!(module_supports_glk2_cached(&kexec_bytes));
    assert!(module_supports_glk2_dtb_r2(&kexec_bytes));
    assert!(!module_supports_glk2_cached(&synthetic_kexec_bytes(b"V1")));

    for (in_place_flag, expected_load_base) in [
        (true, PHYS_STAGING as u32),
        (false, PHYS_LEGACY_ZIMAGE as u32),
    ] {
        let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
        let dtb_bytes = build_synthetic_fdt_v17(in_place_flag, false, false);
        let initramfs_bytes = b"\x28\xb5\x2f\xfdZSTD-FASTBOOT-INITRAMFS-PAYLOAD".repeat(256);

        let (plan, prepared) = prepare_cached_stage_payload_with_initramfs(
            kernel_bytes.clone(),
            &dtb_bytes,
            Some(&initramfs_bytes),
            Some("mzd_boot.stock_pid1=1"),
        )
        .expect("prepare GLK2 with external initramfs");

        assert_eq!(prepared.in_place_boot, in_place_flag);
        let raw = prepared.buffer.as_bytes();
        assert_eq!(raw.len(), plan.payload_aligned_bytes);
        assert_eq!(&raw[..kernel_bytes.len()], kernel_bytes.as_slice());

        let dtb_slice = &raw[kernel_bytes.len()..];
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
            .expect("patched bootargs");
        assert!(got_bootargs.contains("mzd_boot.stock_pid1=1"));

        let expected_off =
            align_up_4096(kernel_bytes.len() + dtb_tot + GLK2_INITRD_HEADROOM_BYTES).unwrap();
        assert_eq!(got_start, expected_load_base + expected_off as u32);
        assert_eq!(got_end, got_start + initramfs_bytes.len() as u32);
        assert_eq!(
            &raw[expected_off..expected_off + initramfs_bytes.len()],
            initramfs_bytes.as_slice()
        );
        assert!(
            raw[kernel_bytes.len() + dtb_tot..expected_off]
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(
            prepared.fnv1a,
            reference_c_fnv1a_words(&raw[..plan.payload_bytes])
        );
    }

    // Empty external initramfs fails closed.
    let k = synthetic_zimage_with_end_header(8192, b"");
    let d = build_synthetic_fdt_v17(true, false, false);
    assert!(prepare_cached_stage_payload_with_initramfs(k, &d, Some(b""), None).is_err());

    // Extra cmdline without external initramfs patches staged DTB /chosen/bootargs in RAM.
    let base_dtb =
        minimal_valid_fdt_with_chosen_bootargs("console=ttymxc1,115200 greenlight.direct_ibc=1");
    let k2 = synthetic_zimage_with_end_header(8192, b"");
    let (_p2, prep2) = prepare_cached_stage_payload_with_initramfs(
        k2.clone(),
        &base_dtb,
        None,
        Some("mzd_boot.live_usb=1"),
    )
    .unwrap();
    let staged_dtb = &prep2.buffer.as_bytes()[k2.len()..];
    let bootargs = read_chosen_bootargs(staged_dtb).unwrap().unwrap();
    assert!(bootargs.contains("mzd_boot.live_usb=1"), "got: {bootargs}");
}

#[test]
fn staged_jump_module_cap_and_slice_bounds_enforced() {
    let dir = TempDir::new("staged-caps");
    let kern = synthetic_zimage_bytes(b"OK-K");
    let dtb = synthetic_dtb_bytes(b"OK-D");

    let mut big_ko = vec![0u8; (MAX_STAGED_JUMP_MODULE_BYTES as usize) + 1];
    big_ko[0..4].copy_from_slice(&mzd_carrier::verify::ELF_MAGIC);
    let b_cap = dir.path().join("big-ko.mzd");
    write_test_mzd_bundle(
        &b_cap,
        &MzdFixtureSpec::new("BigKO", Some(&big_ko), &kern, &dtb, None),
    );
    assert!(matches!(
        verify_mzd_streaming(&b_cap),
        Err(VerifyError::Bundle { .. })
    ));

    assert!(matches!(
        plan_staged_payload_from_slices(&kern, b"NOT-FDT-BYTES-123456"),
        Err(StageError::InvalidZimageHeader(_))
    ));
    let mut big_dtb = vec![0u8; (MAX_DTB_BYTES as usize) + 1];
    big_dtb[0..4].copy_from_slice(&FDT_MAGIC);
    assert!(matches!(
        plan_staged_payload_from_slices(&kern, &big_dtb),
        Err(StageError::InvalidSize { .. })
    ));
}

#[test]
fn dtb_chosen_property_walker_and_glk2_flags_validation() {
    let with_chosen = build_synthetic_fdt_v17(true, false, false);
    assert!(dtb_has_chosen_property(
        &with_chosen,
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(dtb_has_chosen_property(&with_chosen, "bootargs"));
    assert!(!dtb_has_chosen_property(&with_chosen, "nonexistent,prop"));
    assert!(!dtb_has_chosen_property(
        &build_synthetic_fdt_v17(false, false, false),
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(
        &build_synthetic_fdt_v17(false, true, false),
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(
        &build_synthetic_fdt_v17(false, false, true),
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(&[], DTB_INPLACE_ZRELADDR_PROP));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..20],
        DTB_INPLACE_ZRELADDR_PROP
    ));
    assert!(!dtb_has_chosen_property(
        &with_chosen[..with_chosen.len() - 5],
        DTB_INPLACE_ZRELADDR_PROP
    ));

    assert_eq!(resolve_glk2_flags(true), GLKX_FLAG_INPLACE_BOOT);
    assert_eq!(resolve_glk2_flags(false), 0);
    assert!(validate_glk2_flags(0, 4096).is_ok());
    assert!(validate_glk2_flags(GLKX_FLAG_INPLACE_BOOT, 4096).is_ok());
    assert!(validate_glk2_flags(0x02, 4096).is_err());
    assert!(validate_glk2_flags(0x80, 4096).is_err());
    assert_eq!(align_up_32(33), Some(64));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_glk2_refuses_incompatible_kallsyms_before_dev_mem() {
    use mzd_carrier::platform::{CarrierPlatform, PlatformConfig, PlatformError};

    let out = TempDir::new("linux-glk2-kallsyms-gate");
    let kernel_bytes = synthetic_zimage_with_end_header(8192, b"");
    let dtb_bytes = synthetic_dtb_bytes(b"LINUX-GLK2-KALLSYMS");
    let plan = plan_staged_payload_from_slices(&kernel_bytes, &dtb_bytes).unwrap();
    let prepared = prepare_cached_stage_payload(kernel_bytes, &dtb_bytes, &plan).unwrap();

    let proc_dir = out.path().join("proc");
    std::fs::create_dir_all(&proc_dir).unwrap();
    std::fs::write(proc_dir.join("kallsyms"), "80340000 T printk\n").unwrap();

    let mut plat = CarrierPlatform::new(PlatformConfig {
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
}
