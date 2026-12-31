// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking Flight Recorder Unix datagram emitter with zero hot-path heap allocations.

use crate::{FLIGHTREC_SOCK_PATH, now_us};
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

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
        let fd = open_nonblock_dgram_socket();
        let mut addr: libc::sockaddr_un = unsafe { zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_bytes();
        let cap = addr.sun_path.len().saturating_sub(1);
        let n = bytes.len().min(cap);
        // SAFETY: `n < addr.sun_path.len()` and `addr` is zero-initialized.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast::<u8>(),
                n,
            );
        }
        Self { fd, addr }
    }

    fn send_json(&self, data: &[u8]) {
        let Some(ref fd) = self.fd else {
            return;
        };
        if data.is_empty() {
            return;
        }
        // SAFETY: Valid datagram socket, payload buffer, and `sockaddr_un`.
        unsafe {
            let _ = libc::sendto(
                fd.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                libc::MSG_DONTWAIT,
                (&raw const self.addr).cast::<libc::sockaddr>(),
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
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
            if t.idr { "true" } else { "false" },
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
        let ok = match (elapsed_ms, detail) {
            (Some(ms), Some(d)) => write!(
                sb,
                "{{\"ts_us\":{ts_us},\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"{stage}\",\
                 \"elapsed_ms\":{ms:.3},\"detail\":\"{d}\"}}"
            ),
            (Some(ms), None) => write!(
                sb,
                "{{\"ts_us\":{ts_us},\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"{stage}\",\
                 \"elapsed_ms\":{ms:.3}}}"
            ),
            (None, Some(d)) => write!(
                sb,
                "{{\"ts_us\":{ts_us},\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"{stage}\",\
                 \"detail\":\"{d}\"}}"
            ),
            (None, None) => write!(
                sb,
                "{{\"ts_us\":{ts_us},\"src\":\"vpu\",\"t\":\"boot_stage\",\"stage\":\"{stage}\"}}"
            ),
        };
        if ok.is_ok() {
            self.send_json(sb.as_bytes());
        }
    }
}

fn open_nonblock_dgram_socket() -> Option<OwnedFd> {
    #[cfg(target_os = "linux")]
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let raw = unsafe {
        let s = libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM, 0);
        if s >= 0 {
            let fl = libc::fcntl(s, libc::F_GETFL);
            if fl >= 0 {
                let _ = libc::fcntl(s, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
            let _ = libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        s
    };
    if raw < 0 {
        return None;
    }
    let sz: libc::c_int = 512 * 1024;
    // SAFETY: `raw` is a freshly opened valid datagram socket.
    unsafe {
        let _ = libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const sz).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        Some(OwnedFd::from_raw_fd(raw))
    }
}
