// SPDX-License-Identifier: GPL-3.0-or-later
//! `SYS_kexec_load` + `LINUX_REBOOT_CMD_KEXEC` and `oc_kexec_jump.ko` Stock PID-1 execution transports.

#[cfg(target_os = "linux")]
use super::{
    DEFAULT_EMMC_USER_DEV, LINUX_REBOOT_CMD_KEXEC, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
    LvdsServicePauseGuard, blank_lvds_backlight_with_stopped_count, switch_emmc_to_user_area,
};
use super::{KexecStockError, KexecStockPlan, validate_kexec_segments};
use std::path::Path;

/// Testable boundary for `SYS_kexec_load` + `sync()` + eMMC `PARTITION_ACCESS=0` + `LINUX_REBOOT_CMD_KEXEC`.
pub trait KexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError>;
    fn sync_fs(&mut self);
    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError>;
    fn reboot_kexec(&mut self) -> Result<(), KexecStockError>;
}

/// Execute a validated [`KexecStockPlan`] through `transport`.
/// When `load_only` is `true`, calls only `kexec_load` without triggering `reboot_kexec`.
pub fn execute_stock_kexec(
    plan: &KexecStockPlan,
    transport: &mut dyn KexecTransport,
    load_only: bool,
) -> Result<(), KexecStockError> {
    validate_kexec_segments(&plan.segments)?;
    transport.sync_fs();
    transport.kexec_load(plan)?;
    if !load_only {
        transport.sync_fs();
        transport.prepare_emmc_user_area()?;
        transport.reboot_kexec()?;
    }
    Ok(())
}

/// Execute a validated [`KexecStockPlan`] directly from Stock Linux `3.0.35` (`CONFIG_KEXEC=n`)
/// via `oc_kexec_jump.ko` (`GLKX_FLAG_STOCK_PID1` + Page-0 `"SP1H"` handoff) with zero Linux `7`
/// hop in between.
///
/// Enforces fail-closed `.modinfo` capability verification (`glkx_abi=v2_cached` +
/// `glkx_stock_pid1=1`), storage quiesce, LVDS PWM=0 blanking (on Linux), and automatic `GLK2`
/// header scrubbing + RW mount restore if `SYS_init_module` returns an error.
pub fn execute_stock_pid1_via_module(
    plan: &KexecStockPlan,
    module_path: &Path,
    module_bytes: &[u8],
    platform: &mut dyn crate::platform::ChainloadPlatform,
) -> Result<crate::stager::StagedSummary, KexecStockError> {
    validate_kexec_segments(&plan.segments)?;
    if !crate::stager::module_supports_glk2_cached(module_bytes)
        || !crate::stager::module_supports_stock_pid1(module_bytes)
    {
        return Err(KexecStockError::InvalidInput(
            "oc_kexec_jump.ko lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers"
                .to_string(),
        ));
    }
    let (staged_plan, prepared) = crate::stager::prepare_stock_pid1_stage_payload(plan)
        .map_err(|e| KexecStockError::InvalidInput(format!("prepare SP1H payload: {e}")))?;

    platform
        .quiesce_storage()
        .map_err(|e| KexecStockError::Syscall(format!("quiesce storage: {e}")))?;

    let summary = match platform.stage_kernel_cached_v2(prepared, &staged_plan) {
        Ok(s) => s,
        Err(e) => {
            let _ = platform.clear_staged_kernel();
            let _ = platform.restore_storage();
            return Err(KexecStockError::Syscall(format!(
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
        return Err(KexecStockError::Syscall(format!(
            "oc_kexec_jump.ko GLKX_FLAG_STOCK_PID1 load failed: {e}"
        )));
    }
    Ok(summary)
}

/// Native Linux `SYS_kexec_load` + `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` transport.
#[cfg(target_os = "linux")]
pub struct LinuxKexecTransport;

#[cfg(target_os = "linux")]
#[repr(C)]
struct RawKexecSegment {
    buf: *const libc::c_void,
    bufsz: libc::size_t,
    mem: *const libc::c_void,
    memsz: libc::size_t,
}

#[cfg(target_os = "linux")]
impl KexecTransport for LinuxKexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        let raw: Vec<RawKexecSegment> = plan
            .segments
            .iter()
            .map(|seg| RawKexecSegment {
                buf: seg.data.as_ptr().cast::<libc::c_void>(),
                bufsz: seg.data.len(),
                mem: seg.phys_addr as usize as *const libc::c_void,
                memsz: seg.mem_size,
            })
            .collect();

        // SAFETY: `raw` is a validated array of `kexec_segment` structs backed by live `plan.segments`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_kexec_load,
                plan.entry_phys as libc::c_ulong,
                raw.len() as libc::c_ulong,
                raw.as_ptr(),
                plan.arch_flags as libc::c_ulong,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Syscall(format!(
                "SYS_kexec_load(entry=0x{:08x}, nr_segments={}, flags=0x{:x}) failed: {err}",
                plan.entry_phys,
                raw.len(),
                plan.arch_flags
            )));
        }
        Ok(())
    }

    fn sync_fs(&mut self) {
        // SAFETY: `sync(2)` has no preconditions.
        unsafe {
            libc::sync();
        }
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))?;
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        let _lvds_guard = LvdsServicePauseGuard::pause_stock_lvds_service();
        blank_lvds_backlight_with_stopped_count(_lvds_guard.stopped_pids().len());
        // SAFETY: Standard Linux `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` with valid magic constants.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_reboot,
                LINUX_REBOOT_MAGIC1 as libc::c_ulong,
                LINUX_REBOOT_MAGIC2 as libc::c_ulong,
                LINUX_REBOOT_CMD_KEXEC as libc::c_ulong,
                std::ptr::null::<libc::c_void>(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecStockError::Syscall(format!(
                "SYS_reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
        Ok(())
    }
}

/// Non-Linux host stub (fails closed on real syscalls; `--dry-run` works on all hosts).
#[cfg(not(target_os = "linux"))]
pub struct HostStubKexecTransport;

#[cfg(not(target_os = "linux"))]
impl KexecTransport for HostStubKexecTransport {
    fn kexec_load(&mut self, _plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        Err(KexecStockError::UnsupportedHost(
            "SYS_kexec_load requires Linux ARMv7 with CONFIG_KEXEC=y".to_string(),
        ))
    }

    fn sync_fs(&mut self) {}

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        Err(KexecStockError::UnsupportedHost(
            "LINUX_REBOOT_CMD_KEXEC requires Linux ARMv7".to_string(),
        ))
    }
}

/// Construct the native [`KexecTransport`] for the current host OS.
pub fn native_kexec_transport() -> Box<dyn KexecTransport> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxKexecTransport)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStubKexecTransport)
    }
}

/// Deterministic mock [`KexecTransport`] recording exact call order and segment specs.
#[derive(Debug, Default)]
pub struct MockKexecTransport {
    pub calls: Vec<String>,
    pub last_entry: Option<u32>,
    pub last_flags: Option<usize>,
    pub last_segments: Vec<(String, u32, usize, usize)>,
    pub load_error: Option<String>,
    pub reboot_error: Option<String>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecStockPlan) -> Result<(), KexecStockError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_flags = Some(plan.arch_flags);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        if let Some(ref e) = self.load_error {
            return Err(KexecStockError::Syscall(e.clone()));
        }
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecStockError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecStockError> {
        self.calls.push("reboot_kexec".to_string());
        if let Some(ref e) = self.reboot_error {
            return Err(KexecStockError::Syscall(e.clone()));
        }
        Ok(())
    }
}
