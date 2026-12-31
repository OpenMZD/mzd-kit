// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking Flight Recorder Unix datagram emitter with zero hot-path heap allocations.

use crate::{FLIGHTREC_SOCK_PATH, now_us};
use mzd_media_sys::unix_ipc::{create_unix_dgram_nonblock, make_sockaddr_un};
use std::io::Write;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;

struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Write for StackBuf<N> {
    fn write(&mut self, src: &[u8]) -> std::io::Result<usize> {
        let avail = N.saturating_sub(self.len);
        if src.len() > avail {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "stack telemetry buffer full",
            ));
        }
        self.buf[self.len..self.len + src.len()].copy_from_slice(src);
        self.len += src.len();
        Ok(src.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Parameters for one per-frame flight-recorder telemetry datagram.
#[derive(Clone, Copy)]
pub struct FrameTelemetry {
    pub seq: u32,
    pub in_seq: u32,
    pub lag: i32,
    pub bytes: u32,
    pub idr: bool,
    pub read_gap_us: u32,
    pub vpu_us: u32,
    pub present_us: u32,
}

/// Non-blocking `AF_UNIX` `SOCK_DGRAM` emitter for `/run/mzd/flightrec.sock`.
pub struct FlightVpuEmitter {
    fd: Option<OwnedFd>,
    addr: libc::sockaddr_un,
    addr_len: libc::socklen_t,
}

impl Default for FlightVpuEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl FlightVpuEmitter {
    pub fn new() -> Self {
        let path = std::env::var("MZD_FLIGHTREC_SOCK")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| FLIGHTREC_SOCK_PATH.to_string());
        Self::with_path(&path)
    }

    pub fn with_path(path: &str) -> Self {
        let (addr, addr_len, fd) = match make_sockaddr_un(Path::new(path)) {
            Ok((a, len)) => (a, len, create_unix_dgram_nonblock(Some(512 * 1024)).ok()),
            Err(_) => (unsafe { zeroed() }, 0, None),
        };
        Self { fd, addr, addr_len }
    }

    fn send_json(&self, data: &[u8]) {
        let Some(ref fd) = self.fd else {
            return;
        };
        if data.is_empty() {
            return;
        }
        unsafe {
            let _ = libc::sendto(
                fd.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                libc::MSG_DONTWAIT,
                (&raw const self.addr).cast::<libc::sockaddr>(),
                self.addr_len,
            );
        }
    }

    pub fn emit_sps(&self, bytes: u32, w: u16, h: u16) {
        let mut sb = StackBuf::<256>::new();
        if write!(
            sb,
            "{{\"ts_us\":{},\"src\":\"vpu\",\"t\":\"vpu_sps\",\"bytes\":{bytes},\"w\":{w},\"h\":{h}}}",
            now_us()
        )
        .is_ok()
        {
            self.send_json(sb.as_bytes());
        }
    }

    pub fn emit_frame(&self, t: FrameTelemetry) {
        let mut sb = StackBuf::<320>::new();
        if write!(
            sb,
            "{{\"ts_us\":{},\"src\":\"vpu\",\"t\":\"vpu_frame\",\"seq\":{},\"in_seq\":{},\
             \"lag\":{},\"bytes\":{},\"idr\":{},\"read_gap_us\":{},\"vpu_us\":{},\"present_us\":{}}}",
            now_us(),
            t.seq,
            t.in_seq,
            t.lag,
            t.bytes,
            t.idr,
            t.read_gap_us,
            t.vpu_us,
            t.present_us
        )
        .is_ok()
        {
            self.send_json(sb.as_bytes());
        }
    }

    pub fn emit_err(&self, msg: &str) {
        let mut sb = StackBuf::<320>::new();
        if write!(
            sb,
            "{{\"ts_us\":{},\"src\":\"vpu\",\"t\":\"vpu_err\",\"msg\":\"{msg}\"}}",
            now_us()
        )
        .is_ok()
        {
            self.send_json(sb.as_bytes());
        }
    }

    pub fn emit_boot_stage(
        &self,
        stage: &str,
        ts_us: u64,
        elapsed_ms: Option<f64>,
        detail: Option<&str>,
    ) {
        let mut sb = StackBuf::<384>::new();
        let mut ok = write!(
            sb,
            "{{\"ts_us\":{ts_us},\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"{stage}\""
        )
        .is_ok();
        if ok && let Some(ms) = elapsed_ms {
            ok = write!(sb, ",\"elapsed_ms\":{ms:.3}").is_ok();
        }
        if ok && let Some(d) = detail {
            ok = write!(sb, ",\"detail\":\"{d}\"").is_ok();
        }
        if ok && write!(sb, "}}").is_ok() {
            self.send_json(sb.as_bytes());
        }
    }
}
