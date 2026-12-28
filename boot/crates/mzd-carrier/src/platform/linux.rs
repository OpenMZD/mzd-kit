// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Linux platform implementation (ARMv7 Linux 3.0.35 carrier & mainline Linux 7).

use super::devmem::{MappedDevMem, write_vault_handoff_mem};
use super::gpio::{parse_gpio_value, resolve_gpio_active_low};
use super::quiesce::{
    LinuxQuiesceOps, QuiesceOps, QuiesceRollbackState, plan_quiesce_targets,
    quiesce_mounts_with_ops, restore_mounts_with_ops,
};
use super::system_quiesce::{
    Cpu0AffinityGuard, LinuxProcessQuiesceOps, PuClientQuiesceGuard, SecondaryCpuOfflineGuard,
};
use super::{
    ChainloadPlatform, KexecRequest, PlatformConfig, PlatformError, read_bounded_to_string,
};
use crate::manifest::EscapeHatch;
use crate::stager::{
    AlignedStagePayload, GLKX_FLAG_STOCK_PID1, HDR_MAP_BYTES, IbcEmuMode, PreparedCachedPayload,
    StagedPayloadPlan, StagedSummary, USER_VADDR_LIMIT_32, clear_handoff_header,
    resolve_glk2_flags, write_glk2_handoff_header_with_flags,
};
use crate::vault::{
    DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, VaultPackSources,
    collect_vault_bundle, load_vault_cache_file, zeroize_bytes,
};
use std::fs;
use std::path::{Path, PathBuf};

/// RAII guard holding the contiguous `GLK2` userspace payload pinned in RAM (`mlock`) across
/// Step 6b -> Step 7 `SYS_init_module(oc_kexec_jump.ko)`, automatically `munlock`ing on drop.
struct PinnedStagePayload {
    buffer: AlignedStagePayload,
    locked: bool,
}

impl PinnedStagePayload {
    fn pin(buffer: AlignedStagePayload) -> Self {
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
            unsafe {
                let _ = libc::munlock(
                    self.buffer.as_ptr().cast::<libc::c_void>(),
                    self.buffer.byte_len(),
                );
            }
        }
    }
}

/// Real Linux platform implementation (ARMv7 Linux 3.0.35 carrier & mainline Linux 7).
pub struct LinuxPlatform {
    cfg: PlatformConfig,
    /// Tracks mounts transitioned RO or frozen during `quiesce_storage()` for rollback.
    quiesce_rollback: QuiesceRollbackState,
    /// Tracks whether `stage_kernel_cached_v2()` mapped/touched the DDR3 handoff header.
    staged_in_ram: bool,
    /// Tracks whether `stage_vault_for_boot()` wrote a `GLV1` vault into DDR3 `0x37ff2000`.
    vault_staged_in_ram: bool,
    /// Contiguous `mlock`ed userspace payload kept alive across `SYS_init_module` in `GLK2` mode.
    pinned_v2_payload: Option<PinnedStagePayload>,
}

impl Drop for LinuxPlatform {
    fn drop(&mut self) {
        // Defense in depth: never leave a frozen filesystem wedged if dropped before kexec.
        if !self.quiesce_rollback.frozen.is_empty() {
            let mut ops = LinuxQuiesceOps;
            for target in self.quiesce_rollback.frozen.drain(..).rev() {
                let _ = ops.thaw_fs(&target);
            }
        }
    }
}

impl LinuxPlatform {
    pub fn new(cfg: PlatformConfig) -> Self {
        Self {
            cfg,
            quiesce_rollback: QuiesceRollbackState::default(),
            staged_in_ram: false,
            vault_staged_in_ram: false,
            pinned_v2_payload: None,
        }
    }

    fn read_reverse_gpio(&self) -> Result<bool, PlatformError> {
        let explicit_override = self.cfg.reverse_polarity.explicit_override();
        let default_active_low = self.cfg.reverse_polarity.default_active_low();

        // 1. Try existing candidate paths first without mutating sysfs.
        for path in &self.cfg.reverse_gpio_paths {
            if path.exists() {
                let raw = read_bounded_to_string(path, 64).map_err(|e| {
                    PlatformError::ReverseProbe(format!("failed reading {}: {e}", path.display()))
                })?;
                let eff_active_low =
                    resolve_gpio_active_low(path, default_active_low, explicit_override)
                        .map_err(PlatformError::ReverseProbe)?;
                return parse_gpio_value(&raw, eff_active_low)
                    .map_err(|e| PlatformError::ReverseProbe(format!("{}: {e}", path.display())));
            }
        }

        // 2. Fallback: temporarily export GPIO 43 (DI_VIP_SHIFTR), read it, and ALWAYS
        //    unexport it afterward so stock Mazda `cmu_io`/`vim_app` never hits `-EBUSY`!
        //    Freshly exported raw `gpio43` has `active_low = 0` (raw hardware active-HIGH),
        //    while explicit `--reverse-active-low` / `--reverse-active-high` still takes precedence!
        if let Some(gpio_num) = self.cfg.reverse_gpio_export_num {
            let export_path = Path::new("/sys/class/gpio/export");
            let unexport_path = Path::new("/sys/class/gpio/unexport");
            let fallback = PathBuf::from(format!("/sys/class/gpio/gpio{gpio_num}/value"));
            if export_path.exists()
                && !fallback.exists()
                && fs::write(export_path, format!("{gpio_num}\n")).is_ok()
            {
                let result = if fallback.exists() {
                    resolve_gpio_active_low(&fallback, false, explicit_override)
                        .map_err(PlatformError::ReverseProbe)
                        .and_then(|eff_active_low| {
                            read_bounded_to_string(&fallback, 64)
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
                // Unconditionally release our temporary export before returning.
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

    fn check_evdev_hold_back(&self) -> bool {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        // Linux asm-generic/ioctl.h:
        //   EVIOCGKEY(len) = _IOC(_IOC_READ=2, 'E'=0x45, 0x18, len)
        // With len = 96 bytes (covers KEY_MAX = 0x2ff = 767):
        //   (2 << 30) | (96 << 16) | (0x45 << 8) | 0x18 = 0x80604518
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

    fn resolve_vault_blob(&self, boot_dir: &Path) -> Option<Vec<u8>> {
        // 1. Explicit `--vault-file` or `<boot_dir>/mzd-vault.bin` (with read-only legacy fallback).
        let file_cand = self.cfg.vault_file.clone().unwrap_or_else(|| {
            let primary = boot_dir.join(DEFAULT_VAULT_CACHE_FILENAME);
            if primary.exists() {
                primary
            } else {
                let legacy = boot_dir.join(LEGACY_VAULT_CACHE_FILENAME);
                if legacy.exists() { legacy } else { primary }
            }
        });
        if file_cand.exists() {
            match load_vault_cache_file(&file_cand) {
                Ok(b) => return Some(b),
                Err(e) => {
                    eprintln!(
                        "WARN: stage_vault_for_boot: ignoring invalid vault cache {} ({e}); Linux 7 will fall back to /dev/sda4",
                        file_cand.display()
                    );
                }
            }
        }

        // 2. Optional `--vault-dir` (`GL_DATA` directory) fallback when no pre-packed cache exists.
        if let Some(ref vdir) = self.cfg.vault_dir {
            let sources = VaultPackSources {
                data_dir: Some(vdir.clone()),
                ..VaultPackSources::default()
            };
            match collect_vault_bundle(&sources).and_then(|b| {
                if b.is_empty() {
                    Ok(Vec::new())
                } else {
                    b.encode()
                }
            }) {
                Ok(b) if !b.is_empty() => return Some(b),
                Ok(_) => {}
                Err(e) => {
                    eprintln!(
                        "WARN: stage_vault_for_boot: skipping vault dir {} ({e}); Linux 7 will fall back to /dev/sda4",
                        vdir.display()
                    );
                }
            }
        }
        None
    }
}

impl ChainloadPlatform for LinuxPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        self.read_reverse_gpio()
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        match hatch {
            EscapeHatch::None => Ok(false),
            EscapeHatch::HoldBack => {
                if std::env::var("MZD_ESCAPE_HATCH").as_deref() == Ok("1")
                    || std::env::var("GREENLIGHT_ESCAPE_HATCH").as_deref() == Ok("1")
                {
                    return Ok(true);
                }
                if self.cfg.escape_flag_paths.iter().any(|p| p.exists()) {
                    return Ok(true);
                }
                Ok(self.check_evdev_hold_back())
            }
        }
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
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

        let proc_mounts = read_bounded_to_string(&self.cfg.proc_mounts_path, 1024 * 1024).ok();
        let targets = plan_quiesce_targets(
            proc_mounts.as_deref(),
            resolved_boot.as_deref(),
            raw_target,
            self.cfg.tolerate_busy_stock_quiesce,
        );

        let mut ops = LinuxQuiesceOps;
        quiesce_mounts_with_ops(&targets, &mut ops, &mut self.quiesce_rollback)
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        let mut ops = LinuxQuiesceOps;
        restore_mounts_with_ops(&mut ops, &mut self.quiesce_rollback)
    }

    fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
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
        // Map ONLY the 8 KiB trampoline + handoff header pages (0x37ff0000..0x37ff2000):
        // ZERO bulk uncached /dev/mem writes!
        let mut mapped = MappedDevMem::open_and_map(
            &self.cfg.dev_mem_path,
            self.cfg.dev_mem_phys_offset,
            HDR_MAP_BYTES,
        )?;
        self.staged_in_ram = true;
        if prepared.stock_pid1 && self.cfg.ibc_emu_mode.is_enabled() {
            clear_handoff_header(&mut mapped);
            self.staged_in_ram = false;
            return Err(PlatformError::KernelStaging(
                "GLKX_FLAG_STOCK_PID1 is mutually exclusive with IBC emulation".to_string(),
            ));
        }
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot, self.cfg.ibc_emu_mode)
        };
        let summary = write_glk2_handoff_header_with_flags(
            &mut mapped,
            plan,
            prepared.fnv1a,
            user_vaddr,
            flags,
            std::process::id(),
        )
        .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;
        self.pinned_v2_payload = Some(pinned);
        Ok(summary)
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.pinned_v2_payload = None;
        if !self.staged_in_ram {
            return Ok(());
        }
        self.staged_in_ram = false;
        let mut mapped = MappedDevMem::open_and_map(
            &self.cfg.dev_mem_path,
            self.cfg.dev_mem_phys_offset,
            HDR_MAP_BYTES,
        )?;
        clear_handoff_header(&mut mapped);
        Ok(())
    }

    fn stage_vault_for_boot(&mut self, boot_dir: &Path) -> Result<usize, PlatformError> {
        let mut resolved_blob = self.resolve_vault_blob(boot_dir);
        let staged_len = resolved_blob.as_ref().map_or(0, Vec::len);
        let write_res = write_vault_handoff_mem(
            &self.cfg.dev_mem_path,
            self.cfg.vault_phys_offset,
            resolved_blob.as_deref(),
        );
        if let Some(ref mut b) = resolved_blob {
            zeroize_bytes(b);
        }
        write_res?;
        self.vault_staged_in_ram = staged_len > 0;
        Ok(staged_len)
    }

    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        if !self.vault_staged_in_ram {
            return Ok(());
        }
        self.vault_staged_in_ram = false;
        write_vault_handoff_mem(&self.cfg.dev_mem_path, self.cfg.vault_phys_offset, None)
    }

    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        use std::ffi::CString;

        if req.module_bytes.is_empty() {
            return Err(PlatformError::KexecFailed(
                "refusing to load empty kexec module".to_string(),
            ));
        }
        let c_params = CString::new(req.module_params).map_err(|_| {
            PlatformError::KexecFailed("module_params contains interior NUL".to_string())
        })?;

        // 1. Pause & drain active userspace Vivante GC2000/GC320/GC355 (/dev/galcore*) and
        //    CODA960 VPU (/dev/mxc_vpu*) clients BEFORE offlining secondary CPUs or invoking
        //    SYS_init_module(oc_kexec_jump.ko) so all in-flight GPU/VPU AXI bursts finish idle
        //    before oc_kexec_jump.ko asserts SRC_SCR.pu_rst + GPC_CNTR.gpu_vpu_pdn_req ('P'->'Q')!
        //    Declared FIRST so on any error rollback Rust drops guards in exact reverse order:
        //      (a) `_cpu_offline_guard` re-onlines cpu[N..1]
        //      (b) `_cpu0_guard` restores original multi-CPU affinity
        //      (c) `_lvds_guard` resumes `lvds_service`
        //      (d) `_pu_quiesce_guard` sends SIGCONT so stock Mazda UI resumes cleanly!
        let self_pid = std::process::id();
        let parent_pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
        let exclude_pids = [self_pid, parent_pid];
        let _pu_quiesce_guard = PuClientQuiesceGuard::quiesce(
            &self.cfg.proc_dir,
            &exclude_pids,
            LinuxProcessQuiesceOps,
        );

        // 1b. Pause Stock `74.00.324A`'s `lvds_service` (`SIGSTOP` -> RAII `SIGCONT` on error
        //     rollback) and disarm BOTH serializer (0x80) and deserializer (0x90) HDCP with PWM=0
        //     over `/dev/ttymxc0` BEFORE offlining CPUs or invoking `SYS_init_module(oc_kexec_jump.ko)`.
        //     Covers BOTH warm-Stock `boot` (`Try`) AND `kexec-stock --via-kexec-module`
        //     (`Install` / `Resume` / `Restore`) from a single choke point!
        let _lvds_guard = crate::kexec_stock::LvdsServicePauseGuard::pause_matching(
            &self.cfg.proc_dir,
            crate::kexec_stock::STOCK_LVDS_SERVICE_COMM,
            self_pid,
            LinuxProcessQuiesceOps,
        );
        crate::kexec_stock::blank_lvds_backlight_with_stopped_count(
            _lvds_guard.stopped_pids().len(),
        );

        // 2. Pin this thread strictly to CPU 0 BEFORE offlining secondary CPUs or invoking
        //    SYS_init_module(oc_kexec_jump.ko).
        let _cpu0_guard = Cpu0AffinityGuard::pin_current_thread_to_cpu0()?;

        // 3. Cleanly offline secondary CPUs (/sys/devices/system/cpu/cpu[1..N]/online <- 0) so
        //    stock Linux 3.0.35 runs imx_cpu_die() (L1 clean+invalidate, ACTLR.SMP=0, SCU
        //    coherency exit, WFI) BEFORE oc_kexec_jump.ko clears SRC_SCR.CORE1_ENABLE!
        let _cpu_offline_guard = SecondaryCpuOfflineGuard::offline_all(&self.cfg.cpu_sysfs_dir)?;

        // 4. Use SYS_init_module (ARM EABI #128), NOT SYS_finit_module (added in Linux 3.8),
        //    for full compatibility with stock Mazda Connect Linux 3.0.35!
        //    Note: Mazda Gen-1 v1 `oc_kexec.ko` embeds `zImage+dtb` via `.incbin` and reads
        //    bootargs from DTB `chosen/bootargs`; `req.module_params` forwards any CLI overrides.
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

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.cfg.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.cfg.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.cfg.skip_bootloop_tracking
    }
}
