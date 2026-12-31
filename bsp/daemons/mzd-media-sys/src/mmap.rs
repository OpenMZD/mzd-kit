// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe RAII `mmap` wrapper (`MmapRegion`) and symlink-safe SHM file helpers.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;

/// RAII memory-mapped region guaranteeing `munmap` on every exit or error path.
pub struct MmapRegion {
    ptr: NonNull<u8>,
    len: usize,
}

impl MmapRegion {
    /// Map `len` bytes from `fd` at byte offset `offset` with `PROT_READ | PROT_WRITE`, `MAP_SHARED`.
    pub fn map_rw_shared(fd: RawFd, len: usize, offset: libc::off_t) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mmap length must be non-zero",
            ));
        }
        // SAFETY: Valid `fd` and non-zero `len`; return value checked against `MAP_FAILED` and null.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(mapped.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { ptr, len })
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.len` readable bytes for `&self` lifetime.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is uniquely borrowed and valid for `self.len` writable bytes.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// Borrow a strictly bounded read-only subslice `[start .. start + len]`.
    #[inline]
    pub fn subslice(&self, start: usize, len: usize) -> Option<&[u8]> {
        let end = start.checked_add(len)?;
        if end > self.len {
            return None;
        }
        // SAFETY: `start..end` is strictly within `0..self.len`.
        Some(unsafe { slice::from_raw_parts(self.ptr.as_ptr().add(start), len) })
    }

    /// Borrow a strictly bounded mutable subslice `[start .. start + len]`.
    ///
    /// Allows writing inactive pixel slots without creating a mutable alias over concurrently
    /// accessed atomic SHM headers.
    #[inline]
    pub fn subslice_mut(&mut self, start: usize, len: usize) -> Option<&mut [u8]> {
        let end = start.checked_add(len)?;
        if end > self.len {
            return None;
        }
        // SAFETY: `start..end` is strictly within `0..self.len` and `&mut self` grants exclusive access.
        Some(unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr().add(start), len) })
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` originate from a successful `libc::mmap`.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

/// Ensure the parent directory of `path` exists as a real directory (refusing symlinks).
pub fn ensure_parent_dir_no_symlink(path: &Path, mode: u32) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path"));
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent == Path::new("/") {
        return Ok(());
    }
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("parent {} is not a real directory", parent.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(mode));
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Open or create a regular RW shared-memory backing file with `O_NOFOLLOW | O_CLOEXEC`.
///
/// When `preserve_larger` is `true`, an existing larger file is left unshrunk (preserving live
/// shared header fields such as `demand`). Otherwise the file is sized to exactly `size_bytes`.
pub fn open_rw_shm_file(
    path: &Path,
    mode: u32,
    size_bytes: usize,
    preserve_larger: bool,
) -> io::Result<OwnedFd> {
    ensure_parent_dir_no_symlink(path, 0o750)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(mode)
        .open(path)?;
    // SAFETY: `file` is a valid open descriptor.
    unsafe {
        let _ = libc::fchmod(file.as_raw_fd(), mode as libc::mode_t);
    }
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let target = size_bytes as u64;
    if !preserve_larger || meta.len() < target {
        file.set_len(target)?;
    }
    Ok(file.into())
}
