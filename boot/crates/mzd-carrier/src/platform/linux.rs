// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Linux implementation of [`CarrierPlatform`] (ARMv7 Linux 3.0.35 carrier & mainline Linux 7).

use super::devmem::MappedDevMem;
use super::quiesce::{plan_quiesce_targets, quiesce_mounts_linux, restore_mounts_linux};
use super::system_quiesce::{Cpu0AffinityGuard, PuClientQuiesceGuard, SecondaryCpuOfflineGuard};
use super::{
    CarrierPlatform, KexecRequest, PlatformError, parse_gpio_value, read_virtual_utf8_bounded,
    resolve_gpio_active_low,
};
use crate::manifest::EscapeHatch;
use crate::stager::{
    AlignedStagePayload, GLKX_FLAG_STOCK_PID1, PreparedCachedPayload, StagedPayloadPlan,
    StagedSummary, USER_VADDR_LIMIT_32, build_glk2_handoff_header, resolve_glk2_flags,
};
use std::fs;
use std::path::{Path, PathBuf};

/// RAII guard holding the contiguous `GLK2` userspace payload pinned in RAM (`mlock`) across
/// Step 6b -> Step 7 `SYS_init_module(oc_kexec_jump.ko)`, automatically `munlock`ing on drop.
pub(super) struct PinnedStagePayload {
    buffer: AlignedStagePayload,
    locked: bool,
}

impl PinnedStagePayload {
    fn pin(buffer: AlignedStagePayload) -> Self {
        // SAFETY: `buffer` is valid initialized memory of `byte_len()` bytes.
        let rc = unsafe { libc::mlock(buffer.as_ptr().cast::<libc::c_void>(), buffer.byte_len()) };
        Self {
            buffer,
            locked: rc == 0,
        }
    }

    fn as_ptr(&self) -> *const u8 {
        self.buffer.as_ptr()
    }
}

impl Drop for PinnedStagePayload {
    fn drop(&mut self) {
        if self.locked {
            // SAFETY: Matches prior successful `libc::mlock` of identical range.
            unsafe {
                let _ = libc::munlock(
                    self.buffer.as_ptr().cast::<libc::c_void>(),
                    self.buffer.byte_len(),
                );
            }
        }
    }
}

impl CarrierPlatform {
    fn check_evdev_hold_back(&self) -> bool {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        // Linux asm-generic/ioctl.h: EVIOCGKEY(96) = _IOC(_IOC_READ=2, 'E', 0x18, 96)
        const KEY_BYTES: usize = 96;
        const EVIOCGKEY_96: libc::c_ulong = (2u32 << 30) as libc::c_ulong
            | ((KEY_BYTES as libc::c_ulong) << 16)
            | ((b'E' as libc::c_ulong) << 8)
            | 0x18;

        let Ok(entries) = fs::read_dir(&self.cfg.input_dev_dir) else {
            return false;
        };

        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("event") {
                continue;
            }
            let Ok(file) = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(entry.path())
            else {
                continue;
            };
            let mut key_bits = [0u8; KEY_BYTES];
            // SAFETY: `EVIOCGKEY(96)` writes at most `KEY_BYTES` bytes into `key_bits`.
            let rc =
                unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGKEY_96 as _, key_bits.as_mut_ptr()) };
            if rc < 0 {
                continue;
            }
            for &code in &self.cfg.escape_keycodes {
                let byte_idx = (code as usize) / 8;
                let bit_mask = 1u8 << ((code as usize) % 8);
                if byte_idx < KEY_BYTES && (key_bits[byte_idx] & bit_mask) != 0 {
                    return true;
                }
            }
        }
        false
    }

    pub fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        if let Some(engaged) = self.read_existing_reverse_gpio()? {
            return Ok(engaged);
        }

        // Fallback: temporarily export GPIO 43 (DI_VIP_SHIFTR), read it, and ALWAYS
        // unexport it afterward so stock Mazda `cmu_io`/`vim_app` never hits `-EBUSY`.
        if let Some(gpio_num) = self.cfg.reverse_gpio_export_num {
            let explicit_override = self.cfg.reverse_polarity.explicit_override();
            let export_path = Path::new("/sys/class/gpio/export");
            let unexport_path = Path::new("/sys/class/gpio/unexport");
            let fallback = PathBuf::from(format!("/sys/class/gpio/gpio{gpio_num}/value"));
            if export_path.exists()
                && !fallback.exists()
                && fs::write(export_path, format!("{gpio_num}\n")).is_ok()
            {
                let result = if fallback.exists() {
                    resolve_gpio_active_low(&fallback, false, explicit_override)
                        .map_err(|e| PlatformError::ReverseProbe(e.to_string()))
                        .and_then(|eff_active_low| {
                            read_virtual_utf8_bounded(&fallback, 64)
                                .map_err(|e| {
                                    PlatformError::ReverseProbe(format!(
                                        "failed reading exported {}: {e}",
                                        fallback.display()
                                    ))
                                })
                                .and_then(|raw| {
                                    parse_gpio_value(&raw, eff_active_low).map_err(|e| {
                                        PlatformError::ReverseProbe(format!(
                                            "{}: {e}",
                                            fallback.display()
                                        ))
                                    })
                                })
                        })
                } else {
                    Err(PlatformError::ReverseProbe(format!(
                        "exported gpio{gpio_num} value node did not appear"
                    )))
                };
                let _ = fs::write(unexport_path, format!("{gpio_num}\n"));
                return result;
            }
        }

        let tried: Vec<String> = self
            .cfg
            .reverse_gpio_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        Err(PlatformError::ReverseProbe(format!(
            "no Reverse GPIO sysfs node found (tried: {})",
            tried.join(", ")
        )))
    }

    pub fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        if self.is_escape_flag_or_env_set(hatch) {
            return Ok(true);
        }
        Ok(hatch == EscapeHatch::HoldBack && self.check_evdev_hold_back())
    }

    pub fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        let resolved_mount = fs::canonicalize(&self.cfg.quiesce_mount_path)
            .unwrap_or_else(|_| self.cfg.quiesce_mount_path.clone());
        let raw_target = resolved_mount.to_str().ok_or_else(|| {
            PlatformError::StorageQuiesce("non-UTF-8 quiesce mount path".to_string())
        })?;

        let resolved_boot: Option<String> = match self.cfg.boot_mount_path {
            Some(ref boot_path) => {
                let canon = fs::canonicalize(boot_path).unwrap_or_else(|_| boot_path.clone());
                let s = canon.to_str().ok_or_else(|| {
                    PlatformError::StorageQuiesce("non-UTF-8 boot mount path".to_string())
                })?;
                Some(s.to_string())
            }
            None => None,
        };

        let proc_mounts = read_virtual_utf8_bounded(&self.cfg.proc_mounts_path, 1024 * 1024).ok();
        let targets = plan_quiesce_targets(
            proc_mounts.as_deref(),
            resolved_boot.as_deref(),
            raw_target,
            self.cfg.tolerate_busy_stock_quiesce,
        );
        quiesce_mounts_linux(&targets, &mut self.quiesce_rollback)
    }

    pub fn restore_storage(&mut self) -> Result<(), PlatformError> {
        restore_mounts_linux(&mut self.quiesce_rollback)
    }

    pub fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        // Fail-closed Stock Linux 3.0.35 kernel ABI gate strictly BEFORE pinning RAM or
        // mapping/writing the 32-byte GLK2 header into raw physical `/dev/mem` (`0x37ff1000`).
        mzd_boot_kexec::toob::verify_stock_kernel_compatible_at(
            &self.cfg.proc_dir.join("kallsyms"),
        )
        .map_err(|e| {
            PlatformError::KernelStaging(format!("Stock kernel ABI gate refused GLK2 staging: {e}"))
        })?;

        let ptr_addr = prepared.buffer.as_ptr() as usize as u64;
        if ptr_addr == 0
            || !ptr_addr.is_multiple_of(4)
            || ptr_addr >= USER_VADDR_LIMIT_32
            || (plan.payload_aligned_bytes as u64) > (USER_VADDR_LIMIT_32 - ptr_addr)
        {
            return Err(PlatformError::UnsupportedHost(format!(
                "GLK2 cached staging requires a 32-bit userspace virtual address below 0x{USER_VADDR_LIMIT_32:08x} (got 0x{ptr_addr:x})"
            )));
        }

        let pinned = PinnedStagePayload::pin(prepared.buffer);
        let user_vaddr = pinned.as_ptr() as usize as u32;
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot)
        };
        let (words, summary) =
            build_glk2_handoff_header(plan, prepared.fnv1a, user_vaddr, flags, std::process::id())
                .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;

        // Map ONLY the 8 KiB trampoline + handoff header pages (`0x37ff0000..0x37ff2000`).
        let mut mapped = MappedDevMem::open_glk2_header()?;
        self.staged_in_ram = true;
        mapped.write_glk2_header(&words);
        self.pinned_v2_payload = Some(pinned);
        Ok(summary)
    }

    pub fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.pinned_v2_payload = None;
        if !self.staged_in_ram {
            return Ok(());
        }
        self.staged_in_ram = false;
        let mut mapped = MappedDevMem::open_glk2_header()?;
        mapped.clear_glk2_header();
        Ok(())
    }

    pub fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        use std::ffi::CString;

        if req.module_bytes.is_empty() {
            return Err(PlatformError::KexecFailed(
                "refusing to load empty kexec module".to_string(),
            ));
        }
        let c_params = CString::new(req.module_params).map_err(|_| {
            PlatformError::KexecFailed("module_params contains interior NUL".to_string())
        })?;

        // 0. Fail-closed Stock Linux 3.0.35 kernel ABI gate strictly BEFORE pausing PU/LVDS,
        //    offlining CPUs, or loading `oc_kexec_jump.ko`.
        mzd_boot_kexec::toob::verify_stock_kernel_compatible_at(
            &self.cfg.proc_dir.join("kallsyms"),
        )
        .map_err(|e| {
            PlatformError::KexecFailed(format!("Stock kernel ABI gate refused kexec module: {e}"))
        })?;

        // 1. Pause & drain active userspace GPU/VPU clients and Stock `lvds_service` before
        //    offlining secondary CPUs or invoking `SYS_init_module`.
        let self_pid = std::process::id();
        let parent_pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
        let _pu_quiesce_guard =
            PuClientQuiesceGuard::quiesce(&self.cfg.proc_dir, &[self_pid, parent_pid]);

        let _lvds_guard = crate::kexec_stock::LvdsServicePauseGuard::pause_matching(
            &self.cfg.proc_dir,
            crate::kexec_stock::STOCK_LVDS_SERVICE_COMM,
            self_pid,
        );
        crate::kexec_stock::blank_lvds_backlight_with_stopped_count(
            _lvds_guard.stopped_pids().len(),
        );

        // 2. Pin this thread strictly to CPU 0 before offlining secondary CPUs.
        let _cpu0_guard = Cpu0AffinityGuard::pin_current_thread_to_cpu0()?;

        // 3. Cleanly offline secondary CPUs (`cpu[1..N]/online <- 0`).
        let _cpu_offline_guard = SecondaryCpuOfflineGuard::offline_all(&self.cfg.cpu_sysfs_dir)?;

        // 4. `SYS_init_module` (ARM EABI #128, compatible with Stock Linux 3.0.35).
        let rc = unsafe {
            libc::syscall(
                libc::SYS_init_module,
                req.module_bytes.as_ptr(),
                req.module_bytes.len() as libc::c_ulong,
                c_params.as_ptr(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KexecFailed(format!(
                "SYS_init_module({}) failed: {err}",
                req.module_path.display()
            )));
        }
        Ok(())
    }
}
