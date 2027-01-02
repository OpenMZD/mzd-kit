// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly bounded `/dev/mem` physical-memory mapping for the 8 KiB `"GLK2"` trampoline/header
//! window (`0x37ff0000..0x37ff2000`).

#[cfg(target_os = "linux")]
use super::PlatformError;
#[cfg(target_os = "linux")]
use crate::stager::{HDR_MAP_BYTES, HDR_WORD_OFF, PHYS_TRAMP};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::atomic::{Ordering, fence};

/// RAII volatile `/dev/mem` mapping strictly confined to the 8 KiB trampoline + `"GLK2"`
/// handoff descriptor pages (`0x37ff0000..0x37ff2000`).
#[cfg(target_os = "linux")]
pub(super) struct MappedDevMem {
    ptr: *mut u32,
    byte_len: usize,
}

#[cfg(target_os = "linux")]
impl MappedDevMem {
    pub(super) fn open_glk2_header() -> Result<Self, PlatformError> {
        use std::os::fd::AsRawFd;

        let path = Path::new("/dev/mem");
        let off = libc::off_t::try_from(PHYS_TRAMP).map_err(|_| {
            PlatformError::KernelStaging(format!("PHYS_TRAMP 0x{PHYS_TRAMP:x} overflows off_t"))
        })?;

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| PlatformError::KernelStaging(format!("open /dev/mem failed: {e}")))?;

        let meta = file
            .metadata()
            .map_err(|e| PlatformError::KernelStaging(format!("fstat /dev/mem failed: {e}")))?;
        if !meta.file_type().is_char_device() {
            return Err(PlatformError::KernelStaging(
                "refusing non-char-device /dev/mem for GLK2 handoff header".to_string(),
            ));
        }

        // SAFETY: Valid open `/dev/mem` char fd, page-aligned `PHYS_TRAMP`, bounded `HDR_MAP_BYTES` (8 KiB).
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                HDR_MAP_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KernelStaging(format!(
                "mmap(/dev/mem, offset=0x{PHYS_TRAMP:x}, len={HDR_MAP_BYTES}) failed: {err}"
            )));
        }

        Ok(Self {
            ptr: raw.cast::<u32>(),
            byte_len: HDR_MAP_BYTES,
        })
    }

    #[inline]
    fn write_word(&mut self, word_idx: usize, val: u32) {
        assert!(word_idx < self.byte_len / 4, "MappedDevMem write OOB");
        // SAFETY: `self.ptr` is page-aligned and valid for `self.byte_len` bytes.
        unsafe { std::ptr::write_volatile(self.ptr.add(word_idx), val) }
    }

    /// Immediately invalidate `hdr[0]` (`GLK2` magic = 0) and scrub `hdr[1..8]` with barriers.
    pub(super) fn clear_glk2_header(&mut self) {
        fence(Ordering::SeqCst);
        self.write_word(HDR_WORD_OFF, 0);
        fence(Ordering::SeqCst);
        for off in 1..8 {
            self.write_word(HDR_WORD_OFF + off, 0);
        }
        fence(Ordering::SeqCst);
    }

    /// Publish the 32-byte `GLK2` descriptor at `0x37ff1000`, writing `words[0]` (`GLK2_MAGIC`)
    /// LAST after a full memory barrier so partial writes can never appear valid.
    pub(super) fn write_glk2_header(&mut self, words: &[u32; 8]) {
        self.clear_glk2_header();
        for (off, &word) in words.iter().enumerate().skip(1) {
            self.write_word(HDR_WORD_OFF + off, word);
        }
        fence(Ordering::SeqCst);
        self.write_word(HDR_WORD_OFF, words[0]);
        fence(Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
impl Drop for MappedDevMem {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was returned by `libc::mmap` with length `self.byte_len`.
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), self.byte_len);
        }
    }
}
