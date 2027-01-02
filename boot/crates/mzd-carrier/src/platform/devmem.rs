// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly bounded `/dev/mem` physical-memory mapping for the 8 KiB `"GLK2"` trampoline/header
//! window (`0x37ff0000..0x37ff2000`).

#[cfg(target_os = "linux")]
use super::PlatformError;
#[cfg(target_os = "linux")]
use crate::stager::{HDR_MAP_BYTES, PHYS_TRAMP, StagingRegion};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
#[cfg(target_os = "linux")]
use std::path::Path;

/// RAII volatile `/dev/mem` mapping strictly confined to the 8 KiB trampoline + `"GLK2"`
/// handoff descriptor pages (`0x37ff0000..0x37ff2000`).
#[cfg(target_os = "linux")]
pub(super) struct MappedDevMem {
    ptr: *mut u32,
    byte_len: usize,
}

#[cfg(target_os = "linux")]
impl MappedDevMem {
    pub(super) fn open_and_map(
        path: &Path,
        phys_offset: u64,
        map_bytes: usize,
    ) -> Result<Self, PlatformError> {
        use std::os::fd::AsRawFd;

        if !phys_offset.is_multiple_of(4096) || map_bytes != HDR_MAP_BYTES {
            return Err(PlatformError::KernelStaging(format!(
                "invalid /dev/mem mapping request: offset=0x{phys_offset:x} len={map_bytes} (expected {HDR_MAP_BYTES})"
            )));
        }
        let end_offset = phys_offset.checked_add(map_bytes as u64).ok_or_else(|| {
            PlatformError::KernelStaging("mapping offset + len overflow".to_string())
        })?;
        let off = libc::off_t::try_from(phys_offset).map_err(|_| {
            PlatformError::KernelStaging(format!("phys_offset 0x{phys_offset:x} overflows off_t"))
        })?;

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| {
                PlatformError::KernelStaging(format!("open {} failed: {e}", path.display()))
            })?;

        let meta = file.metadata().map_err(|e| {
            PlatformError::KernelStaging(format!("fstat {} failed: {e}", path.display()))
        })?;
        let ft = meta.file_type();
        if ft.is_char_device() {
            // Real `/dev/mem`: strictly confined to the 8 KiB GLK2 header window [0x37ff0000, 0x37ff2000).
            if phys_offset != PHYS_TRAMP || map_bytes != HDR_MAP_BYTES {
                return Err(PlatformError::KernelStaging(format!(
                    "refusing char device mapping [0x{phys_offset:x}, 0x{end_offset:x}) outside GLK2 header window [0x{PHYS_TRAMP:x}, 0x{:x})",
                    PHYS_TRAMP + (HDR_MAP_BYTES as u64)
                )));
            }
        } else if ft.is_file() {
            // Regular backing file (Linux test harness): enforce length >= end_offset to prevent SIGBUS!
            if meta.len() < end_offset {
                return Err(PlatformError::KernelStaging(format!(
                    "backing file {} too small ({} bytes < required {end_offset} bytes)",
                    path.display(),
                    meta.len()
                )));
            }
        } else {
            return Err(PlatformError::KernelStaging(format!(
                "refusing non-char/non-regular staging target {} (block devices, FIFOs, sockets, dirs forbidden)",
                path.display()
            )));
        }

        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KernelStaging(format!(
                "mmap({}, offset=0x{phys_offset:x}, len={map_bytes}) failed: {err}",
                path.display()
            )));
        }

        Ok(Self {
            ptr: raw.cast::<u32>(),
            byte_len: map_bytes,
        })
    }
}

#[cfg(target_os = "linux")]
impl StagingRegion for MappedDevMem {
    fn len_words(&self) -> usize {
        self.byte_len / 4
    }

    fn read_word(&self, word_idx: usize) -> u32 {
        assert!(word_idx < self.len_words(), "MappedDevMem read OOB");
        unsafe { std::ptr::read_volatile(self.ptr.add(word_idx)) }
    }

    fn write_word(&mut self, word_idx: usize, val: u32) {
        assert!(word_idx < self.len_words(), "MappedDevMem write OOB");
        unsafe { std::ptr::write_volatile(self.ptr.add(word_idx), val) }
    }
}

#[cfg(target_os = "linux")]
impl Drop for MappedDevMem {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), self.byte_len);
        }
    }
}
