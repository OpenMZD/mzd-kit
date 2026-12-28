// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-safe atomic framing (`GLP1`), IEEE 802.3 CRC32, standard RFC 4648 base64,
//! secret buffer zeroization, and double-buffered
//! `open(O_CREAT|O_EXCL|O_NOFOLLOW) -> write -> fsync -> rename -> fsync(dir_fd)` persistence.
//!
//! Format on disk (human-inspectable & forward-compatible):
//! ```text
//! GLP1 crc32=a1b2c3d4 schema=1 gen=7 ts=1764988800 len=1234
//! <UTF-8 JSON payload bytes>
//! ```
//! The CRC32 covers the canonical metadata prefix followed by the exact UTF-8 JSON body:
//! ```text
//! GLP1 schema=<schema> gen=<gen> ts=<ts> len=<len>\n<UTF-8 JSON payload bytes>
//! ```
//! So:
//! - Any torn write, bit-rot, zeroed flash block, OR header metadata tamper (`schema`, `gen`,
//!   `ts`, `len`) is caught BEFORE JSON parsing.
//! - Future `#[serde(default)]` schema additions never cause false CRC mismatches.

mod framing;
mod io;

pub use framing::{
    b64_decode, b64_encode, compute_frame_crc32, crc32, decode_framed, encode_framed, now_epoch_s,
};
pub use io::{
    DoubleBufferSpec, atomic_write_file, atomic_write_file_on_dev, fsync_dir, fsync_file,
    load_double_buffered, load_double_buffered_validated, read_regular_bounded,
    save_double_buffered, save_double_buffered_on_dev, verify_dir_st_dev,
};
pub(crate) use io::{is_non_posix_chmod_error, open_dir_nofollow};

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{Ordering, compiler_fence};

/// Framing magic prefix for Greenlight Persistence v1 files.
pub const FRAME_MAGIC: &str = "GLP1";

/// Metadata header parsed from a `GLP1` framed record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub crc32: u32,
    pub schema: u32,
    pub generation: u64,
    pub updated_epoch_s: u64,
    pub payload_len: u64,
}

/// Outcome of loading a double-buffered `GLP1` file (`primary` + `.bak`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoubleBufferLoad<T> {
    /// Loaded cleanly from the primary file.
    Primary { header: FrameHeader, value: T },
    /// Primary was missing, corrupt, or failed semantic validation; recovered cleanly from `.bak`.
    RecoveredFromBackup {
        header: FrameHeader,
        value: T,
        primary_error: String,
    },
    /// Neither primary nor backup exists (fresh data partition).
    NotFound,
}

/// Errors returned by framed atomic persistence operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityError {
    Io {
        path: PathBuf,
        source: String,
    },
    SymlinkRejected {
        path: PathBuf,
    },
    MountBoundaryViolation {
        path: PathBuf,
        expected_dev: u64,
        actual_dev: u64,
    },
    TooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    InvalidFrame {
        path: PathBuf,
        reason: String,
    },
    CrcMismatch {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    UnsupportedSchema {
        path: PathBuf,
        got: u32,
        expected: u32,
    },
    ValidationFailed {
        path: PathBuf,
        reason: String,
    },
    Serialize(String),
    Deserialize {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for IntegrityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
            Self::SymlinkRejected { path } => {
                write!(f, "symlink rejected at {}", path.display())
            }
            Self::MountBoundaryViolation {
                path,
                expected_dev,
                actual_dev,
            } => write!(
                f,
                "mount boundary violation at {}: expected st_dev {expected_dev}, got {actual_dev}",
                path.display()
            ),
            Self::TooLarge { path, size, limit } => {
                write!(
                    f,
                    "file {} size {size} exceeds safety cap {limit}",
                    path.display()
                )
            }
            Self::InvalidFrame { path, reason } => {
                write!(f, "invalid GLP1 frame in {}: {reason}", path.display())
            }
            Self::CrcMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "CRC32 mismatch in {}: expected {expected:08x}, got {actual:08x}",
                path.display()
            ),
            Self::UnsupportedSchema {
                path,
                got,
                expected,
            } => write!(
                f,
                "unsupported schema {got} in {} (expected {expected})",
                path.display()
            ),
            Self::ValidationFailed { path, reason } => {
                write!(
                    f,
                    "semantic validation failed for {}: {reason}",
                    path.display()
                )
            }
            Self::Serialize(s) => write!(f, "serialization failed: {s}"),
            Self::Deserialize { path, reason } => {
                write!(f, "JSON decode failed for {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for IntegrityError {}

// ── Secret Buffer Zeroization ────────────────────────────────────────────────

/// Overwrite a byte slice with zeros using volatile writes so the compiler cannot elide it.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed pointer to a `u8`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zeroize a `String`'s UTF-8 buffer in place and clear its length.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: Writing all 0x00 bytes produces valid UTF-8, and we immediately clear `s`.
    unsafe {
        zeroize_bytes(s.as_bytes_mut());
    }
    s.clear();
}

/// Owned byte buffer whose contents are automatically zeroized on drop.
pub struct ZeroizingBytes(pub Vec<u8>);

impl ZeroizingBytes {
    pub fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }

    pub fn from_vec(v: Vec<u8>) -> Self {
        Self(v)
    }

    pub fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Deref for ZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ZeroizingBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for ZeroizingBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ZeroizingBytes(<redacted len={}>)", self.0.len())
    }
}
