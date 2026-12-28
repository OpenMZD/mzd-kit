// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly receive-only Linux serial readers (UART5 RS-485 RDS-TMC, UART3 GNSS NMEA) and
//! read-only SNVS hardware RTC (`RTC_RD_TIME`) probe.

use crate::sdlp::{decode_sdlp_payload, SdlpDecoder, SdlpMessage, SdlpStats};
use crate::vip::HW_RS485_BUF_EN_GPIO;
use mzd_protocol::{TimeObservation, TimeSource};
use mzdd_core::gnss::{GnssEpoch, GnssNmeaParser};
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::time::civil_to_utc_ms;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

pub const UART3_GNSS_DEV: &str = "/dev/ttymxc2";
pub const UART5_RDS_DEV: &str = "/dev/ttymxc4";
pub const RTC0_DEV_PATH: &str = "/dev/rtc0";

/// Open a serial device strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`)
/// in raw 8N1 mode at `baud` with a 100 ms idle read timeout (`VMIN = 0, VTIME = 1`).
fn open_raw_ro_uart(path: &Path, baud: libc::speed_t) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let fd = file.as_raw_fd();
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::cfmakeraw(&mut tio);
        tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
        tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
        if libc::cfsetispeed(&mut tio, baud) != 0 || libc::cfsetospeed(&mut tio, baud) != 0 {
            return Err(io::Error::last_os_error());
        }
        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 1; // 100 ms read timeout for clean idle flush & thread exit
        if libc::tcsetattr(fd, libc::TCSAFLUSH, &tio) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

/// Receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) RS-485 TAU Tuner Data Services SDLP reader
/// with `GPIO102` (`DO_RS485_BUF_EN`) driven LOW for RX enable.
pub struct Rs485RdsPort {
    file: File,
    decoder: SdlpDecoder,
    rx_buf: [u8; 512],
}

impl Rs485RdsPort {
    pub fn open_default() -> Option<Self> {
        Self::open_default_result().ok()
    }

    pub fn open_default_result() -> io::Result<Self> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_RS485_BUF_EN_GPIO}"));
        if !dir.exists() {
            if let Err(e) = fs::write(
                "/sys/class/gpio/export",
                format!("{HW_RS485_BUF_EN_GPIO}\n"),
            ) {
                eprintln!("mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} export failed: {e}");
            }
        }
        if let Err(e) = fs::write(dir.join("direction"), "out\n") {
            eprintln!("mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} direction=out failed: {e}");
        }
        if let Err(e) = fs::write(dir.join("value"), "0\n") {
            eprintln!(
                "mzd-rds: WARNING: GPIO{HW_RS485_BUF_EN_GPIO} value=0 (RX enable) failed: {e}"
            );
        }

        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`), matching stock
        // RS-485 tuner data service open flags plus symlink/exec safety.
        let file = open_raw_ro_uart(Path::new(UART5_RDS_DEV), libc::B500000)?;
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic SDLP decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            decoder: SdlpDecoder::new(),
            rx_buf: [0u8; 512],
        }
    }

    #[inline]
    pub const fn stats(&self) -> SdlpStats {
        self.decoder.stats()
    }

    /// Read available UART5 bytes, run the zero-alloc SDLP framing/CRC state machine, and append
    /// any decoded 4-block RDS/RBDS groups (from `msg_id = 0x01`) into `out`.
    ///
    /// Returns the number of raw wire bytes read (0 on 100 ms idle timeout or transient error).
    pub fn poll_rds_groups_into(&mut self, out: &mut Vec<RdsRawGroup>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => return 0,
        };
        let chunk = &self.rx_buf[..n];
        self.decoder.feed_bytes_ref(chunk, |res| {
            if let Ok(frame) = res {
                if let Ok(SdlpMessage::RdsTmc(tmc)) = decode_sdlp_payload(frame) {
                    out.extend(tmc.groups());
                }
            }
        });
        n
    }
}

/// Strictly receive-only UART3 (`/dev/ttymxc2`, 115200 8N1 raw) ST Teseo II `STA8088` GNSS reader.
///
/// Opens the serial port strictly with `O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC` (zero writes
/// possible to receiver flash/config) and feeds checksum-verified 1 Hz NMEA-0183 epochs through
/// [`GnssNmeaParser`] (producing both `EvtTimeObservation` and `EvtGnssFix`).
pub struct GnssUartPort {
    file: File,
    parser: GnssNmeaParser,
    rx_buf: [u8; 512],
}

impl GnssUartPort {
    pub fn open_default() -> io::Result<Self> {
        Self::open(Path::new(UART3_GNSS_DEV))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`) — kernel rejects
        // any write syscall with EBADF so receiver flash/NVRAM can never be mutated.
        let file = open_raw_ro_uart(path, libc::B115200)?;
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic GNSS decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            parser: GnssNmeaParser::default(),
            rx_buf: [0u8; 512],
        }
    }

    #[cfg(test)]
    pub(super) fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.file.as_raw_fd()
    }

    /// Read available UART3 bytes, run [`GnssNmeaParser`], and append completed epochs into `out`.
    /// On a 100 ms idle timeout (`read == 0`), flushes any pending epoch that has been quiet for
    /// `>= 150 ms` (handling receivers that omit `$xxVTG`).
    pub fn poll_epochs_into(&mut self, now_mono_ms: u64, out: &mut Vec<GnssEpoch>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => {
                self.parser.flush_if_idle(now_mono_ms, 150, out);
                return 0;
            }
        };
        self.parser
            .push_bytes_into(&self.rx_buf[..n], now_mono_ms, out);
        n
    }
}

/// Linux UAPI `struct rtc_time` (`<linux/rtc.h>`, 36 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxRtcTime {
    tm_sec: libc::c_int,
    tm_min: libc::c_int,
    tm_hour: libc::c_int,
    tm_mday: libc::c_int,
    tm_mon: libc::c_int,
    tm_year: libc::c_int,
    tm_wday: libc::c_int,
    tm_yday: libc::c_int,
    tm_isdst: libc::c_int,
}

/// `_IOR('p', 0x09, struct rtc_time)` (`0x80247009` on ARM/ARM64/x86_64 Linux).
const RTC_RD_TIME: libc::Ioctl = 0x8024_7009u32 as libc::Ioctl;

/// Strictly read-only probe of Linux hardware RTC (`/dev/rtc0`, i.MX6Q SNVS RTC) via `RTC_RD_TIME`.
///
/// Reports the raw hardware observation honestly with zero opinionated date filtering (even `1970-01-01`
/// is reported as-is so Guests decide policy). Returns `None` when the device node is absent.
/// Layer 1 NEVER calls `RTC_SET_TIME` or `clock_settime()`.
pub fn read_rtc_observation(path: &Path, observed_mono_ms: u64) -> Option<TimeObservation> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!(
                "mzdd: RTC probe failed opening {}: {e} (reporting invalid RTC observation)",
                path.display()
            );
            return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms));
        }
    };
    let mut rt = LinuxRtcTime::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), RTC_RD_TIME, &mut rt) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        eprintln!(
            "mzdd: RTC_RD_TIME ioctl failed on {}: {err} (reporting invalid RTC observation)",
            path.display()
        );
        return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms));
    }
    let year = 1900i32.checked_add(rt.tm_year);
    let month = rt.tm_mon.checked_add(1).and_then(|m| u32::try_from(m).ok());
    let day = u32::try_from(rt.tm_mday).ok();
    let hour = u32::try_from(rt.tm_hour).ok();
    let min = u32::try_from(rt.tm_min).ok();
    let sec = u32::try_from(rt.tm_sec).ok();
    let utc_ms = match (year, month, day, hour, min, sec) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) => {
            civil_to_utc_ms(y, mo, d, h, mi, s, 0)
        }
        _ => None,
    };
    match utc_ms {
        Some(ms) => Some(TimeObservation {
            source: TimeSource::Rtc,
            valid: true,
            observed_mono_ms,
            utc_ms: Some(ms),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(1_000),
        }),
        None => {
            eprintln!(
                "mzdd: RTC_RD_TIME on {} returned unrepresentable calendar date (tm_year={} tm_mon={} tm_mday={} {:02}:{:02}:{:02}); reporting invalid RTC observation",
                path.display(),
                rt.tm_year,
                rt.tm_mon,
                rt.tm_mday,
                rt.tm_hour,
                rt.tm_min,
                rt.tm_sec
            );
            Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms))
        }
    }
}

/// Strictly read-only probe of `/dev/rtc0` at `observed_mono_ms`.
pub fn read_rtc0_observation(observed_mono_ms: u64) -> Option<TimeObservation> {
    read_rtc_observation(Path::new(RTC0_DEV_PATH), observed_mono_ms)
}
