// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-drop, strictly opt-in Stage 2 USB diagnostic logger (`mzd-drive-logs/mzd-boot.log`).
//!
//! Safety & durability invariants:
//! - Captures Stage 2 / `mzd-boot` events with monotonic timestamps into a bounded
//!   `<= 256 KiB` RAM ring buffer (zero eMMC writes, zero `/dev/ffx00` touches).
//! - **Strictly opt-in:** NEVER writes anything to any USB drive unless a regular,
//!   non-symlink `MZD_DRIVE_DIAG` marker file exists at that FAT32 partition's root.
//!   An unarmed USB drive is NEVER remounted RW (literally zero filesystem writes).
//! - **Zero UI stall:** Periodic ~5 s flushes run on a background worker thread off the
//!   VIP SPI Commander thread, mutually exclusive with `LiveUsbScanner`, plus a final
//!   blocking flush + `fsync` + `sync` + RCU-safe unmount right before `WDOG1` warm reset / kexec.
//! - **Bounded size & symlink-safe:** Appends across boots and rotates
//!   `mzd-boot.log` -> `mzd-boot.log.prev` when size would exceed `4 MiB`
//!   (`4_194_304` B, preserving up to `8 MiB` total Stage 2 history across dozens
//!   of boots), refusing symlinks on marker, directory, active log, and rotated log.

#[cfg(target_os = "linux")]
mod linux_flush;
#[cfg(test)]
mod tests;
mod usb_io;

pub use usb_io::{
    flush_bytes_to_armed_mount_root, flush_final_before_reboot_best_effort,
    flush_to_any_armed_usb_blocking, flush_to_existing_ro_mount, is_armed_diag_root_ro,
    is_removable_sd_dev_path, mounted_devices_from_proc_mounts, parse_proc_mounts_for_target,
};

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Opt-in root marker file required on a removable FAT32 USB drive before any write.
pub const DIAG_MARKER_NAME: &str = "MZD_DRIVE_DIAG";
/// Directory created under the armed USB root (shared with `drive-diag.sh`).
pub const DIAG_LOGS_DIR_NAME: &str = "mzd-drive-logs";
/// Active Stage 2 diagnostic log filename under `mzd-drive-logs/`.
pub const DIAG_LOG_FILE_NAME: &str = "mzd-boot.log";
/// Single-generation rotated log filename under `mzd-drive-logs/`.
pub const DIAG_LOG_ROTATED_NAME: &str = "mzd-boot.log.prev";
/// Maximum RAM ring buffer capacity (`256 KiB`).
pub const RAM_RING_MAX_BYTES: usize = 256 * 1024;
/// Maximum single log line byte length before truncation.
pub const MAX_SINGLE_LINE_BYTES: usize = 4096;
/// Maximum on-USB `mzd-boot.log` size (`4 MiB`) before rotating to `mzd-boot.log.prev` (`8 MiB` total).
pub const USB_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Periodic non-blocking USB flush cadence during interactive Stage 2 menu sessions.
pub const PERIODIC_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Default tmpfs path used to carry RAM ring lines seamlessly across an in-place Stage 2 re-exec.
pub const PRE_REEXEC_LOG_PATH: &str = "/run/mzd-boot-pre-reexec.log";
/// Maximum serialized pre-reexec ring snapshot size (`RAM_RING_MAX_BYTES` + header headroom).
const MAX_REEXEC_SNAPSHOT_BYTES: usize = RAM_RING_MAX_BYTES + 128;
const REEXEC_SNAPSHOT_HEADER_PREFIX: &str = "#mzd-ring-v1 ";

/// Outcome of a single USB diagnostic log flush attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushOutcome {
    /// No armed removable FAT32 USB partition (`MZD_DRIVE_DIAG` regular file) found.
    NotArmed,
    /// RAM buffer has no unflushed bytes since the last successful flush.
    NothingToWrite,
    /// Pending bytes were durably written and `fsync`ed to `mzd-drive-logs/mzd-boot.log`.
    Written { bytes: usize, rotated: bool },
}

/// Pending bytes snapshot taken from [`Stage2DiagRing`] prior to writing to USB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLogSnapshot {
    pub bytes: Vec<u8>,
    pub end_offset: u64,
    pub dropped_reported: u64,
}

/// Bounded in-memory monotonic ring buffer with incremental flush cursor.
pub struct Stage2DiagRing {
    started_at: Instant,
    max_bytes: usize,
    buf: VecDeque<u8>,
    /// Monotonic count of all bytes ever appended to `buf` (including evicted prefix).
    total_written: u64,
    /// Monotonic byte offset already durably flushed to USB.
    flushed_through: u64,
    /// Unflushed bytes evicted by ring wraparound prior to the next flush.
    dropped_unflushed: u64,
    session_banner_emitted: bool,
}

impl Stage2DiagRing {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            started_at: Instant::now(),
            max_bytes: max_bytes.max(1024),
            buf: VecDeque::new(),
            total_written: 0,
            flushed_through: 0,
            dropped_unflushed: 0,
            session_banner_emitted: false,
        }
    }

    pub fn init_session_banner(&mut self, context: &str, cmdline_hint: Option<&str>) {
        if self.session_banner_emitted {
            return;
        }
        self.session_banner_emitted = true;
        let clean_ctx = sanitize_single_line(context);
        let banner = if clean_ctx.is_empty() {
            "=== MZD-BOOT SESSION ===\n".to_string()
        } else {
            format!("=== MZD-BOOT SESSION ({clean_ctx}) ===\n")
        };
        self.push_raw_bytes(banner.as_bytes());
        if let Some(cmd) = cmdline_hint {
            let trimmed = sanitize_single_line(cmd);
            if !trimmed.is_empty() {
                self.record_line(&format!("STAGE2_CMDLINE: {trimmed}"));
            }
        }
    }

    pub fn record_line(&mut self, msg: &str) {
        if !self.session_banner_emitted {
            self.session_banner_emitted = true;
            self.push_raw_bytes(b"=== MZD-BOOT SESSION ===\n");
        }
        let elapsed_s = self.started_at.elapsed().as_secs_f64();
        for raw_line in msg.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let clean = sanitize_single_line(line);
            let formatted = format!("[{elapsed_s:7.3}s] {clean}\n");
            self.push_raw_bytes(formatted.as_bytes());
        }
    }

    fn push_raw_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let slice = if data.len() > self.max_bytes {
            let skipped = (data.len() - self.max_bytes) as u64;
            self.total_written = self.total_written.saturating_add(skipped);
            self.dropped_unflushed = self.dropped_unflushed.saturating_add(skipped);
            &data[data.len() - self.max_bytes..]
        } else {
            data
        };

        let need_evict = self
            .buf
            .len()
            .saturating_add(slice.len())
            .saturating_sub(self.max_bytes);
        if need_evict > 0 {
            let mut evicted = 0usize;
            while evicted < need_evict && !self.buf.is_empty() {
                self.buf.pop_front();
                evicted += 1;
            }
            // Drop any partial leading line left behind after ring eviction so flushed output
            // always begins cleanly on a newline boundary.
            while let Some(&front) = self.buf.front() {
                self.buf.pop_front();
                if front == b'\n' {
                    break;
                }
            }
            let head_offset = self.total_written.saturating_sub(self.buf.len() as u64);
            if head_offset > self.flushed_through {
                let lost = head_offset - self.flushed_through;
                self.dropped_unflushed = self.dropped_unflushed.saturating_add(lost);
                self.flushed_through = head_offset;
            }
        }

        self.buf.extend(slice.iter().copied());
        self.total_written = self.total_written.saturating_add(slice.len() as u64);
    }

    pub fn has_pending(&self) -> bool {
        self.total_written > self.flushed_through || self.dropped_unflushed > 0
    }

    pub fn snapshot_pending(&self) -> Option<PendingLogSnapshot> {
        if !self.has_pending() {
            return None;
        }
        let head_offset = self.total_written.saturating_sub(self.buf.len() as u64);
        let start_offset = self.flushed_through.max(head_offset);
        let skip = (start_offset - head_offset) as usize;
        let mut out = Vec::with_capacity(self.buf.len().saturating_sub(skip) + 64);
        if self.dropped_unflushed > 0 {
            let note = format!(
                "[  ring ] ... dropped {} bytes before USB flush ...\n",
                self.dropped_unflushed
            );
            out.extend_from_slice(note.as_bytes());
        }
        let (s1, s2) = self.buf.as_slices();
        if skip < s1.len() {
            out.extend_from_slice(&s1[skip..]);
            out.extend_from_slice(s2);
        } else {
            let skip2 = skip - s1.len();
            if skip2 < s2.len() {
                out.extend_from_slice(&s2[skip2..]);
            }
        }
        if out.is_empty() {
            return None;
        }
        Some(PendingLogSnapshot {
            bytes: out,
            end_offset: self.total_written,
            dropped_reported: self.dropped_unflushed,
        })
    }

    pub fn mark_flushed(&mut self, end_offset: u64, dropped_reported: u64) {
        if end_offset > self.flushed_through {
            self.flushed_through = end_offset.min(self.total_written);
        }
        self.dropped_unflushed = self.dropped_unflushed.saturating_sub(dropped_reported);
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Return the last `max_lines` non-empty diagnostic lines currently held in the RAM ring.
    pub fn tail_lines(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 || self.buf.is_empty() {
            return Vec::new();
        }
        let (s1, s2) = self.buf.as_slices();
        let mut raw = Vec::with_capacity(s1.len() + s2.len());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(s2);
        let text = String::from_utf8_lossy(&raw);
        let mut lines: Vec<String> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect();
        if lines.len() > max_lines {
            lines.drain(..lines.len() - max_lines);
        }
        lines
    }

    /// Serialize the current RAM ring and flush cursor so a self-reexec'd PID 1 retains full
    /// pre-reexec history without duplicating already-flushed USB bytes.
    pub fn export_reexec_snapshot(&self) -> Vec<u8> {
        let head_offset = self.total_written.saturating_sub(self.buf.len() as u64);
        let flushed_in_buf = self
            .flushed_through
            .saturating_sub(head_offset)
            .min(self.buf.len() as u64);
        let header = format!(
            "{REEXEC_SNAPSHOT_HEADER_PREFIX}flushed={flushed_in_buf} dropped={}\n",
            self.dropped_unflushed
        );
        let (s1, s2) = self.buf.as_slices();
        let mut out = Vec::with_capacity(header.len() + s1.len() + s2.len());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(s1);
        out.extend_from_slice(s2);
        out
    }

    /// Restore a snapshot produced by [`Self::export_reexec_snapshot`]. Returns the payload byte
    /// count restored into the ring buffer.
    pub fn restore_reexec_snapshot(&mut self, raw: &[u8]) -> Result<usize, String> {
        let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
            return Err("malformed pre-reexec diag snapshot (missing header newline)".to_string());
        };
        let header = std::str::from_utf8(&raw[..nl])
            .map_err(|_| "malformed pre-reexec diag snapshot (non-UTF-8 header)".to_string())?;
        let rest = header
            .strip_prefix(REEXEC_SNAPSHOT_HEADER_PREFIX)
            .ok_or_else(|| "malformed pre-reexec diag snapshot (bad magic header)".to_string())?;
        let mut flushed_in_buf: Option<u64> = None;
        let mut dropped: Option<u64> = None;
        for tok in rest.split_whitespace() {
            if let Some(v) = tok.strip_prefix("flushed=") {
                flushed_in_buf = v.parse::<u64>().ok();
            } else if let Some(v) = tok.strip_prefix("dropped=") {
                dropped = v.parse::<u64>().ok();
            }
        }
        let (Some(flushed), Some(dropped_cnt)) = (flushed_in_buf, dropped) else {
            return Err("malformed pre-reexec diag snapshot (missing cursor fields)".to_string());
        };
        let payload = &raw[nl + 1..];
        let trimmed = if payload.len() > self.max_bytes {
            &payload[payload.len() - self.max_bytes..]
        } else {
            payload
        };
        let evicted = payload.len().saturating_sub(trimmed.len()) as u64;
        self.buf.clear();
        self.buf.extend(trimmed.iter().copied());
        self.total_written = trimmed.len() as u64;
        self.flushed_through = flushed.saturating_sub(evicted).min(self.total_written);
        self.dropped_unflushed = dropped_cnt.saturating_add(evicted.saturating_sub(flushed));
        if !trimmed.is_empty() {
            self.session_banner_emitted = true;
        }
        Ok(trimmed.len())
    }
}

fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SINGLE_LINE_BYTES));
    for ch in raw.chars() {
        if out.len() >= MAX_SINGLE_LINE_BYTES {
            break;
        }
        if ch == '\t' || (!ch.is_control() && ch != '\u{007f}') {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

fn global_ring() -> &'static Mutex<Stage2DiagRing> {
    static RING: OnceLock<Mutex<Stage2DiagRing>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(Stage2DiagRing::new(RAM_RING_MAX_BYTES)))
}

/// Initialize the Stage 2 diagnostic log session header (idempotent; also snapshots `/proc/cmdline`
/// on Linux so Stage 1 timing/retry/warm-boot parameters are recorded automatically).
pub fn init_session(context: &str) {
    #[cfg(target_os = "linux")]
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok();
    #[cfg(not(target_os = "linux"))]
    let cmdline: Option<String> = None;

    if let Ok(mut ring) = global_ring().lock() {
        ring.init_session_banner(context, cmdline.as_deref());
    }
}

/// Record a diagnostic line into the bounded Stage 2 RAM ring buffer (monotonic timestamped).
pub fn record_line(msg: &str) {
    if let Ok(mut ring) = global_ring().lock() {
        ring.record_line(msg);
    }
}

/// Emit a line to stdout AND record it in the Stage 2 diagnostic RAM ring buffer.
pub fn log_stdout(msg: &str) {
    println!("{msg}");
    record_line(msg);
}

/// Emit a line to stderr AND record it in the Stage 2 diagnostic RAM ring buffer.
pub fn log_stderr(msg: &str) {
    eprintln!("{msg}");
    record_line(msg);
}

/// Returns `true` if the global Stage 2 RAM ring buffer has unflushed bytes.
pub fn has_pending_bytes() -> bool {
    global_ring()
        .lock()
        .map(|r| r.has_pending())
        .unwrap_or(false)
}

/// Snapshot pending unflushed bytes from the global Stage 2 RAM ring buffer.
pub fn snapshot_pending() -> Option<PendingLogSnapshot> {
    global_ring().lock().ok().and_then(|r| r.snapshot_pending())
}

/// Advance the global Stage 2 RAM ring cursor after a durable USB flush succeeds.
pub fn mark_flushed(end_offset: u64, dropped_reported: u64) {
    if let Ok(mut ring) = global_ring().lock() {
        ring.mark_flushed(end_offset, dropped_reported);
    }
}

/// Return the last `max_lines` diagnostic lines currently held in the global Stage 2 RAM ring.
pub fn tail_lines(max_lines: usize) -> Vec<String> {
    global_ring()
        .lock()
        .map(|r| r.tail_lines(max_lines))
        .unwrap_or_default()
}

/// Atomically persist the global Stage 2 RAM ring snapshot to `path` (e.g. tmpfs
/// [`PRE_REEXEC_LOG_PATH`]) right before an in-place Stage 2 `execve`. Refuses symlinks.
pub fn save_ring_to_path(path: &std::path::Path) -> Result<usize, String> {
    let bytes = global_ring()
        .lock()
        .map_err(|_| "diag ring mutex poisoned".to_string())?
        .export_reexec_snapshot();
    usb_io::save_reexec_snapshot_atomic(path, &bytes)?;
    Ok(bytes.len())
}

/// Load a pre-reexec RAM ring snapshot from `path` into the global ring and immediately unlink
/// `path`. Returns `Ok(0)` when `path` does not exist. Refuses symlinks and oversized files.
pub fn restore_ring_from_path_and_unlink(path: &std::path::Path) -> Result<usize, String> {
    let Some(raw) = usb_io::read_and_unlink_reexec_snapshot(path, MAX_REEXEC_SNAPSHOT_BYTES)?
    else {
        return Ok(0);
    };
    global_ring()
        .lock()
        .map_err(|_| "diag ring mutex poisoned".to_string())?
        .restore_reexec_snapshot(&raw)
}
