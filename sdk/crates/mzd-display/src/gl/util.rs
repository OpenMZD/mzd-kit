// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared low-level helpers for GL backends (zero-alloc Y-flip, C-string lookup, dynamic loader).

#[cfg(target_os = "linux")]
use core::ffi::CStr;
use core::ffi::{c_char, c_void};
use std::ffi::CString;

/// Flip an `RGBA8888` image vertically in-place (OpenGL bottom-up -> `display.shm` top-down)
/// with strictly zero heap allocations.
pub(crate) fn flip_rgba_rows_in_place(buf: &mut [u8], width: usize, height: usize) {
    let row_bytes = width.saturating_mul(4);
    if row_bytes == 0 || height < 2 || buf.len() < row_bytes.saturating_mul(height) {
        return;
    }
    let half = height / 2;
    let (top_half, bot_half) = buf.split_at_mut(half * row_bytes);
    let bot_offset = (height - 2 * half) * row_bytes;
    let bot_rows = &mut bot_half[bot_offset..bot_offset + half * row_bytes];
    for y in 0..half {
        let top_row = &mut top_half[y * row_bytes..(y + 1) * row_bytes];
        let bot_y = half - 1 - y;
        let bot_row = &mut bot_rows[bot_y * row_bytes..(bot_y + 1) * row_bytes];
        top_row.swap_with_slice(bot_row);
    }
}

/// Convert a NUL-terminated GL string pointer safely into an owned `String`.
///
/// # Safety
/// `ptr` must either be null or point to a valid NUL-terminated C string (or at least 8192 readable
/// bytes).
pub(super) unsafe fn cstr_to_string(ptr: *const u8) -> String {
    if ptr.is_null() {
        return "unknown".to_string();
    }
    let mut len = 0usize;
    while len < 8192 && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = core::slice::from_raw_parts(ptr, len);
    String::from_utf8_lossy(slice).into_owned()
}

/// Invoke a C symbol lookup closure with a NUL-terminated ASCII name using a stack buffer
/// (zero heap allocation for symbol names up to 127 bytes).
pub(super) fn with_c_symbol<F>(name: &str, f: F) -> *const c_void
where
    F: FnOnce(*const c_char) -> *const c_void,
{
    let bytes = name.as_bytes();
    if bytes.contains(&0) {
        return core::ptr::null();
    }
    if bytes.len() < 128 {
        let mut buf = [0u8; 128];
        buf[..bytes.len()].copy_from_slice(bytes);
        f(buf.as_ptr() as *const c_char)
    } else if let Ok(cstr) = CString::new(name) {
        f(cstr.as_ptr())
    } else {
        core::ptr::null()
    }
}

#[cfg(target_os = "linux")]
pub(super) fn last_dlerror() -> String {
    // SAFETY: `dlerror` returns either null or a valid NUL-terminated error string.
    unsafe {
        let err = libc::dlerror();
        if err.is_null() {
            "unknown dlerror".to_string()
        } else {
            CStr::from_ptr(err).to_string_lossy().into_owned()
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn dlopen_any(candidates: &[&str], flags: libc::c_int) -> Result<*mut c_void, String> {
    let mut errors = Vec::with_capacity(candidates.len());
    for &name in candidates {
        let cname = CString::new(name).map_err(|_| format!("invalid soname: {name}"))?;
        // SAFETY: `cname` is a valid NUL-terminated string.
        let handle = unsafe { libc::dlopen(cname.as_ptr(), flags) };
        if !handle.is_null() {
            return Ok(handle);
        }
        errors.push(format!("{name}: {}", last_dlerror()));
    }
    Err(format!("dlopen failed ({})", errors.join("; ")))
}

/// Resolve a required symbol from a live `dlopen` handle into a function pointer type `T`.
///
/// # Safety
/// `handle` must be a valid `dlopen` handle and `T` must match the target symbol's C ABI signature.
#[cfg(target_os = "linux")]
pub(super) unsafe fn dlsym_req<T: Copy>(handle: *mut c_void, symbol: &str) -> Result<T, String> {
    let csym = CString::new(symbol).map_err(|_| format!("invalid symbol: {symbol}"))?;
    let p = libc::dlsym(handle, csym.as_ptr());
    if p.is_null() {
        return Err(format!("dlsym({symbol}) failed: {}", last_dlerror()));
    }
    Ok(core::mem::transmute_copy(&p))
}

/// Resolve an optional symbol from a live `dlopen` handle into a function pointer type `T`.
///
/// # Safety
/// `handle` must be a valid `dlopen` handle and `T` must match the target symbol's C ABI signature.
#[cfg(target_os = "linux")]
pub(super) unsafe fn dlsym_opt<T: Copy>(handle: *mut c_void, symbol: &str) -> Option<T> {
    let csym = CString::new(symbol).ok()?;
    let p = libc::dlsym(handle, csym.as_ptr());
    if p.is_null() {
        None
    } else {
        Some(core::mem::transmute_copy(&p))
    }
}
