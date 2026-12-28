// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly bounded `/dev/mem` physical-memory windows:
//! - 8 KiB `"GLK2"` trampoline/header window (`0x37ff0000..0x37ff2000`)
//! - 8 KiB `"GLV1"` RAM vault handoff window (`0x37ff2000..0x37ff4000`)
//! - 4 KiB i.MX6Q `WDOG1_WCR` warm-reset window (`0x020bc000..0x020bd000`)

use super::PlatformError;
#[cfg(target_os = "linux")]
use crate::stager::{HDR_MAP_BYTES, PHYS_TRAMP, StagingRegion};
use crate::vault::{MAX_VAULT_HANDOFF_BYTES, PHYS_VAULT, zeroize_bytes};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// RAII zeroizing page buffer ensuring secret vault copies are scrubbed on every exit path.
struct ZeroizingPage(Vec<u8>);

impl Drop for ZeroizingPage {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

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

/// Read the 8 KiB `GLV1` RAM vault handoff slot from physical memory (default `/dev/mem` at
/// `0x37ff2000`) or a regular backing file (for host tests), optionally zero-scrubbing the slot
/// immediately after reading so secret pairing keys never linger in DDR3 (#45).
///
/// Safety invariants:
/// - Opens with `O_NOFOLLOW | O_CLOEXEC` (and `O_SYNC` for char devices).
/// - On a real char device (`/dev/mem`), strictly refuses any physical address other than
///   `PHYS_VAULT` (`0x37ff2000`) so arbitrary RAM/MMIO reads or writes are impossible.
/// - Rejects block devices, FIFOs, sockets, symlinks, and directories.
pub fn read_vault_handoff_mem(
    dev_path: Option<&Path>,
    phys_addr: u64,
    scrub: bool,
) -> Result<Vec<u8>, PlatformError> {
    let path = dev_path.unwrap_or_else(|| Path::new("/dev/mem"));
    let end_off = validate_vault_window(phys_addr)?;

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true).write(scrub);
    let mut flags = libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if dev_path.is_none() || path == Path::new("/dev/mem") {
        flags |= libc::O_SYNC;
    }
    open_opts.custom_flags(flags);

    let mut file = open_opts.open(path).map_err(|e| {
        PlatformError::KernelStaging(format!("open {} for vault failed: {e}", path.display()))
    })?;
    let meta = file.metadata().map_err(|e| {
        PlatformError::KernelStaging(format!("fstat {} for vault failed: {e}", path.display()))
    })?;
    let ft = meta.file_type();

    if ft.is_char_device() {
        return read_vault_char_dev(&file, path, phys_addr, scrub);
    }
    if ft.is_file() {
        return read_vault_regular_file(&mut file, path, meta.len(), phys_addr, end_off, scrub);
    }
    Err(PlatformError::KernelStaging(format!(
        "refusing non-char/non-regular vault target {}",
        path.display()
    )))
}

fn validate_vault_window(phys_addr: u64) -> Result<u64, PlatformError> {
    if !phys_addr.is_multiple_of(4096) {
        return Err(PlatformError::KernelStaging(format!(
            "vault phys_addr 0x{phys_addr:x} is not 4 KiB page-aligned"
        )));
    }
    phys_addr
        .checked_add(MAX_VAULT_HANDOFF_BYTES as u64)
        .ok_or_else(|| PlatformError::KernelStaging("vault offset overflow".to_string()))
}

fn read_vault_char_dev(
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] file: &fs::File,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] path: &Path,
    phys_addr: u64,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] scrub: bool,
) -> Result<Vec<u8>, PlatformError> {
    if phys_addr != PHYS_VAULT {
        return Err(PlatformError::KernelStaging(format!(
            "refusing char device vault access at 0x{phys_addr:x} (strictly confined to PHYS_VAULT 0x{PHYS_VAULT:x})"
        )));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::{Ordering, fence};

        let off = libc::off_t::try_from(phys_addr).map_err(|_| {
            PlatformError::KernelStaging(format!("phys_addr 0x{phys_addr:x} overflows off_t"))
        })?;
        let prot = if scrub {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MAX_VAULT_HANDOFF_BYTES,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KernelStaging(format!(
                "mmap({}, 0x{phys_addr:x}, {MAX_VAULT_HANDOFF_BYTES}) failed: {err}",
                path.display()
            )));
        }
        let ptr = raw.cast::<u32>();
        let words = MAX_VAULT_HANDOFF_BYTES / 4;
        let mut out = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
        fence(Ordering::SeqCst);
        for i in 0..words {
            let w = unsafe { std::ptr::read_volatile(ptr.add(i)) };
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        if scrub {
            fence(Ordering::SeqCst);
            for i in 0..words {
                unsafe { std::ptr::write_volatile(ptr.add(i), 0u32) };
            }
            fence(Ordering::SeqCst);
        }
        unsafe {
            libc::munmap(raw, MAX_VAULT_HANDOFF_BYTES);
        }
        Ok(out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(PlatformError::UnsupportedHost(
            "char device /dev/mem vault read requires Linux".to_string(),
        ))
    }
}

fn read_vault_regular_file(
    file: &mut fs::File,
    path: &Path,
    file_len: u64,
    phys_addr: u64,
    end_off: u64,
    scrub: bool,
) -> Result<Vec<u8>, PlatformError> {
    if file_len < end_off {
        return Err(PlatformError::KernelStaging(format!(
            "vault backing file {} too small ({file_len} < {end_off} bytes)",
            path.display(),
        )));
    }
    file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
        PlatformError::KernelStaging(format!("seek {} to 0x{phys_addr:x}: {e}", path.display()))
    })?;
    let mut out = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
    file.read_exact(&mut out).map_err(|e| {
        PlatformError::KernelStaging(format!("read vault from {}: {e}", path.display()))
    })?;
    if scrub {
        file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
            PlatformError::KernelStaging(format!("seek {} for scrub: {e}", path.display()))
        })?;
        // Heap-allocated to keep stack frames tiny under Stock Linux 3.0.35's 128 KiB stack.
        let zeros = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
        file.write_all(&zeros).map_err(|e| {
            PlatformError::KernelStaging(format!("scrub vault in {}: {e}", path.display()))
        })?;
        let _ = file.sync_data();
    }
    Ok(out)
}

/// Write a validated `<= 8 KiB` `GLV1` vault blob (or zero-scrub the 8 KiB slot when `blob` is
/// `None`) into physical `0x37ff2000..0x37ff3fff` (or a regular test backing file) before kexec.
///
/// Safety: Strictly confined to `PHYS_VAULT` (`0x37ff2000`) on real `/dev/mem` char devices.
pub fn write_vault_handoff_mem(
    dev_path: &Path,
    phys_addr: u64,
    blob: Option<&[u8]>,
) -> Result<(), PlatformError> {
    let end_off = validate_vault_window(phys_addr)?;
    if let Some(b) = blob
        && b.len() > MAX_VAULT_HANDOFF_BYTES
    {
        return Err(PlatformError::KernelStaging(format!(
            "vault blob {} exceeds {MAX_VAULT_HANDOFF_BYTES} bytes",
            b.len()
        )));
    }

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_SYNC | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev_path)
        .map_err(|e| {
            PlatformError::KernelStaging(format!(
                "open {} for vault write: {e}",
                dev_path.display()
            ))
        })?;
    let meta = file.metadata().map_err(|e| {
        PlatformError::KernelStaging(format!("fstat {} for vault write: {e}", dev_path.display()))
    })?;
    let ft = meta.file_type();

    // Heap-allocated to keep stack frames tiny under Stock Linux 3.0.35's 128 KiB stack,
    // and RAII-zeroized on every exit path.
    let mut page = ZeroizingPage(vec![0u8; MAX_VAULT_HANDOFF_BYTES]);
    if let Some(b) = blob {
        page.0[..b.len()].copy_from_slice(b);
    }

    if ft.is_char_device() {
        return write_vault_char_dev(&file, dev_path, phys_addr, &page.0);
    }
    if ft.is_file() {
        return write_vault_regular_file(
            &mut file,
            dev_path,
            meta.len(),
            phys_addr,
            end_off,
            &page.0,
        );
    }
    Err(PlatformError::KernelStaging(format!(
        "refusing non-char/non-regular vault target {}",
        dev_path.display()
    )))
}

fn write_vault_char_dev(
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] file: &fs::File,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] dev_path: &Path,
    phys_addr: u64,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] page: &[u8],
) -> Result<(), PlatformError> {
    if phys_addr != PHYS_VAULT {
        return Err(PlatformError::KernelStaging(format!(
            "refusing char device vault write at 0x{phys_addr:x} (strictly confined to PHYS_VAULT 0x{PHYS_VAULT:x})"
        )));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::{Ordering, fence};

        let off = libc::off_t::try_from(phys_addr).map_err(|_| {
            PlatformError::KernelStaging(format!("phys_addr 0x{phys_addr:x} overflows off_t"))
        })?;
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MAX_VAULT_HANDOFF_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KernelStaging(format!(
                "mmap({}, 0x{phys_addr:x}, {MAX_VAULT_HANDOFF_BYTES}) failed: {err}",
                dev_path.display()
            )));
        }
        let ptr = raw.cast::<u32>();
        let words = MAX_VAULT_HANDOFF_BYTES / 4;
        // Write magic word 0 LAST after barrier so a partial write can never look valid!
        unsafe { std::ptr::write_volatile(ptr, 0u32) };
        fence(Ordering::SeqCst);
        for i in 1..words {
            let w = u32::from_le_bytes(page[i * 4..i * 4 + 4].try_into().unwrap());
            unsafe { std::ptr::write_volatile(ptr.add(i), w) };
        }
        fence(Ordering::SeqCst);
        let w0 = u32::from_le_bytes(page[0..4].try_into().unwrap());
        unsafe { std::ptr::write_volatile(ptr, w0) };
        fence(Ordering::SeqCst);
        unsafe {
            libc::munmap(raw, MAX_VAULT_HANDOFF_BYTES);
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(PlatformError::UnsupportedHost(
            "char device /dev/mem vault write requires Linux".to_string(),
        ))
    }
}

fn write_vault_regular_file(
    file: &mut fs::File,
    dev_path: &Path,
    file_len: u64,
    phys_addr: u64,
    end_off: u64,
    page: &[u8],
) -> Result<(), PlatformError> {
    if file_len < end_off {
        return Err(PlatformError::KernelStaging(format!(
            "vault backing file {} too small ({file_len} < {end_off} bytes)",
            dev_path.display(),
        )));
    }
    file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
        PlatformError::KernelStaging(format!("seek {} for vault write: {e}", dev_path.display()))
    })?;
    file.write_all(page).map_err(|e| {
        PlatformError::KernelStaging(format!("write vault to {}: {e}", dev_path.display()))
    })?;
    let _ = file.sync_data();
    Ok(())
}
