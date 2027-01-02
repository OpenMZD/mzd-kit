// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock `3.0.35` kexec re-exports from [`mzd_boot_kexec`] plus the thin `oc_kexec_jump.ko`
//! (`GLKX_FLAG_STOCK_PID1` + Page-0 `"SP1H"`) execution helper for Stock Linux `3.0.35`
//! (`CONFIG_KEXEC=n`).

#[cfg(not(target_os = "linux"))]
pub use mzd_boot_kexec::kexec::HostStubKexecTransport;
pub use mzd_boot_kexec::kexec::{
    ARM_SHIM_BYTES, ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE, ATAG_RAMDISK,
    ATAG_REVISION, ATAGS_PAGE_OFFSET, DEFAULT_EMMC_USER_DEV, DEFAULT_STOCK_ATAG_REVISION,
    DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES, KEXEC_ARCH_ARM, KEXEC_PAGE_SIZE,
    KexecError, KexecPlan, KexecSegmentSpec, KexecTransport, LINUX_REBOOT_CMD_KEXEC,
    LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LVDS_BACKLIGHT_BLANK_CMD, LVDS_DESER_HDCP_OFF_CMD,
    LVDS_PRE_KEXEC_FRAME_GAP_MS, LVDS_PRE_KEXEC_HDCP_OFF_PASSES, LVDS_SER_HDCP_OFF_CMD,
    MAX_STOCK_CMDLINE_BYTES, MAX_STOCK_INITRD_BYTES, MAX_STOCK_ZIMAGE_SOLO,
    MAX_STOCK_ZIMAGE_WITH_INITRD, PHYS_ATAGS_ADDR, PHYS_ATAGS_PAGE, PHYS_DRAM_BASE, PHYS_SHIM_PAGE,
    PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE, STOCK_LVDS_SERVICE_COMM, StockKexecInputs, align_up_page,
    blank_lvds_backlight_best_effort, build_arm_kexec_shim, build_ibc_atags_page,
    discover_pids_by_comm, execute_kexec_plan as execute_stock_kexec, native_kexec_transport,
    plan_stock_kexec_with_inputs as plan_stock_kexec, run_lvds_pre_kexec_disarm,
    switch_emmc_to_user_area, validate_kexec_segments,
};
#[cfg(target_os = "linux")]
pub use mzd_boot_kexec::kexec::{
    LinuxKexecTransport, LvdsServicePauseGuard, blank_lvds_backlight_with_stopped_count,
};
pub use mzd_boot_kexec::toob::{
    ExtractedToobStock, MAX_TOOB_IMAGE_BYTES, extract_stock_from_toob_bytes,
    extract_stock_from_toob_image, read_regular_bounded,
};

use std::path::Path;

/// Execute a validated [`KexecPlan`] directly from Stock Linux `3.0.35` (`CONFIG_KEXEC=n`)
/// via `oc_kexec_jump.ko` (`GLKX_FLAG_STOCK_PID1` + Page-0 `"SP1H"` handoff) with zero Linux `7`
/// hop in between.
///
/// Enforces fail-closed `.modinfo` capability verification (`glkx_abi=v2_cached` +
/// `glkx_stock_pid1=1`), storage quiesce, LVDS PWM=0 + HDCP-off disarm (on Linux), and
/// automatic `GLK2` header scrubbing + RW mount restore if `SYS_init_module` returns an error.
pub fn execute_stock_pid1_via_module(
    plan: &KexecPlan,
    module_path: &Path,
    module_bytes: &[u8],
    platform: &mut dyn crate::platform::ChainloadPlatform,
) -> Result<crate::stager::StagedSummary, KexecError> {
    validate_kexec_segments(&plan.segments)?;
    if !crate::stager::module_supports_glk2_cached(module_bytes)
        || !crate::stager::module_supports_stock_pid1(module_bytes)
    {
        return Err(KexecError::InvalidInput(
            "oc_kexec_jump.ko lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers"
                .to_string(),
        ));
    }
    let (staged_plan, prepared) = crate::stager::prepare_stock_pid1_stage_payload(plan)
        .map_err(|e| KexecError::InvalidInput(format!("prepare SP1H payload: {e}")))?;

    platform
        .quiesce_storage()
        .map_err(|e| KexecError::Syscall(format!("quiesce storage: {e}")))?;

    let summary = match platform.stage_kernel_cached_v2(prepared, &staged_plan) {
        Ok(s) => s,
        Err(e) => {
            let _ = platform.clear_staged_kernel();
            let _ = platform.restore_storage();
            return Err(KexecError::Syscall(format!(
                "stage GLKX_FLAG_STOCK_PID1 header: {e}"
            )));
        }
    };

    let empty_path = Path::new("");
    let req = crate::platform::KexecRequest {
        module_bytes,
        module_path,
        kernel_path: empty_path,
        dtb_path: empty_path,
        initramfs_path: None,
        cmdline: None,
        module_params: "",
    };
    if let Err(e) = platform.kexec_load_module(&req) {
        let _ = platform.clear_staged_kernel();
        let _ = platform.restore_storage();
        return Err(KexecError::Syscall(format!(
            "oc_kexec_jump.ko GLKX_FLAG_STOCK_PID1 load failed: {e}"
        )));
    }
    Ok(summary)
}
