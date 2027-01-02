// SPDX-License-Identifier: GPL-3.0-or-later
//! Concrete Unix-socket D-Bus transport and SASL EXTERNAL authentication handshake.

use super::{DbusError, DBUS_SYSTEM_SOCKET_PATHS};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) struct UnixDbusTransport {
    stream: UnixStream,
}

fn poll_fd(fd: libc::c_int, events: libc::c_short, deadline: Instant) -> io::Result<bool> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Ok(false);
        }
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

impl UnixDbusTransport {
    pub(super) fn connect_system_bus() -> Result<Self, DbusError> {
        for path in DBUS_SYSTEM_SOCKET_PATHS {
            if Path::new(path).exists() {
                return Self::connect_path(Path::new(path));
            }
        }
        Err(DbusError::Io("system_bus_socket not found".into()))
    }

    pub(super) fn connect_path(path: &Path) -> Result<Self, DbusError> {
        let stream = UnixStream::connect(path).map_err(|e| DbusError::Io(e.to_string()))?;
        stream
            .set_nonblocking(true)
            .map_err(|e| DbusError::Io(e.to_string()))?;
        Ok(Self { stream })
    }

    pub(super) fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), DbusError> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut written = 0usize;
        while written < data.len() {
            match self.stream.write(&data[written..]) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let ready = poll_fd(self.stream.as_raw_fd(), libc::POLLOUT, deadline)
                        .map_err(|e| DbusError::Io(e.to_string()))?;
                    if !ready {
                        return Err(DbusError::Timeout);
                    }
                }
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
        Ok(())
    }

    pub(super) fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }

    pub(super) fn read_blocking_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.stream.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !poll_fd(self.stream.as_raw_fd(), libc::POLLIN, deadline)? {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "dbus timeout"));
                    }
                }
                other => return other,
            }
        }
    }
}

fn read_sasl_line(
    transport: &mut UnixDbusTransport,
    timeout: Duration,
) -> Result<String, DbusError> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(DbusError::Timeout);
        }
        match transport.read_blocking_timeout(&mut byte, rem) {
            Ok(0) => return Err(DbusError::Disconnected),
            Ok(_) => {
                line.push(byte[0]);
                if line.len() > 512 {
                    return Err(DbusError::Auth("SASL line too long".into()));
                }
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                    return String::from_utf8(line)
                        .map_err(|_| DbusError::Auth("invalid SASL".into()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(DbusError::Timeout),
            Err(e) => return Err(DbusError::Io(e.to_string())),
        }
    }
}

pub(super) fn sasl_auth_external(
    transport: &mut UnixDbusTransport,
    uid: u32,
) -> Result<(), DbusError> {
    let hex: String = uid
        .to_string()
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    transport.write_all_bytes(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
    let resp = read_sasl_line(transport, Duration::from_secs(2))?;
    if resp.starts_with("OK ") {
        return transport.write_all_bytes(b"BEGIN\r\n");
    }
    transport.write_all_bytes(b"AUTH EXTERNAL\r\n")?;
    let resp2 = read_sasl_line(transport, Duration::from_secs(2))?;
    let ok = if resp2.starts_with("DATA") {
        transport.write_all_bytes(b"DATA\r\n")?;
        read_sasl_line(transport, Duration::from_secs(2))?.starts_with("OK ")
    } else {
        resp2.starts_with("OK ")
    };
    if ok {
        transport.write_all_bytes(b"BEGIN\r\n")
    } else {
        Err(DbusError::Auth(format!("SASL rejected: {resp}/{resp2}")))
    }
}
