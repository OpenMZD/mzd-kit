// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux `/dev/spidev1.0` VIP SPI bus (`VipSpiBus`), `GPIO42` falling-edge IRQ, `DO_WDI`
//! (`GPIO84`) hardware watchdog kicker (`WdiKicker`), and zero-alloc `pread` sysfs GPIO probes.

use super::constants::{
    HW_ACC_SENSE_GPIO, HW_REVERSE_GPIO, HW_WDI_GPIO, VIP_FRAME_LEN, VIP_SPI_DEV, VIP_SPI_MODE,
    VIP_SPI_SPEED_HZ,
};
use mzdd_core::HalError;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const SPI_IOC_WR_MODE: libc::c_ulong = 0x4001_6b01;
const SPI_IOC_WR_BITS_PER_WORD: libc::c_ulong = 0x4001_6b03;
const SPI_IOC_WR_MAX_SPEED_HZ: libc::c_ulong = 0x4004_6b04;
const SPI_IOC_MESSAGE_1: libc::c_ulong = 0x4020_6b00;

#[repr(C)]
#[derive(Default)]
struct SpiIocTransfer {
    tx_buf: u64,
    rx_buf: u64,
    len: u32,
    speed_hz: u32,
    delay_usecs: u16,
    bits_per_word: u8,
    cs_change: u8,
    tx_nbits: u8,
    rx_nbits: u8,
    word_delay_usecs: u8,
    pad: u8,
}

/// Zero-allocation 1-syscall sysfs GPIO read via `pread(fd, buf, 2, 0)`.
#[inline]
pub(crate) fn pread_gpio_bool(fd: RawFd) -> Option<bool> {
    let mut buf = [0u8; 2];
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    if n <= 0 {
        return None;
    }
    match buf[0] {
        b'1' => Some(true),
        b'0' => Some(false),
        _ => None,
    }
}

pub(crate) fn open_gpio_input_file(gpio: u32) -> Option<File> {
    let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
    if !dir.exists() {
        let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
    }
    let _ = fs::write(dir.join("direction"), "in\n");
    File::open(dir.join("value")).ok()
}

fn open_gpio_falling_irq(gpio: u32) -> Option<File> {
    let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
    if !dir.exists() {
        if let Err(e) = fs::write("/sys/class/gpio/export", format!("{gpio}\n")) {
            eprintln!("mzd-vip: GPIO{gpio} IRQ export failed: {e}");
        }
    }
    if let Err(e) = fs::write(dir.join("direction"), "in\n") {
        eprintln!("mzd-vip: GPIO{gpio} IRQ direction=in failed: {e}");
        return None;
    }
    if let Err(e) = fs::write(dir.join("active_low"), "0\n") {
        eprintln!("mzd-vip: GPIO{gpio} IRQ active_low=0 failed: {e}");
    }
    if let Err(e) = fs::write(dir.join("edge"), "falling\n") {
        eprintln!("mzd-vip: GPIO{gpio} IRQ edge=falling failed: {e}");
        return None;
    }
    let file = match File::open(dir.join("value")) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("mzd-vip: GPIO{gpio} IRQ value open failed: {e}");
            return None;
        }
    };
    let _ = pread_gpio_bool(file.as_raw_fd()); // clear initial pending edge
    Some(file)
}

pub fn probe_acc_on() -> bool {
    match open_gpio_input_file(HW_ACC_SENSE_GPIO).and_then(|f| pread_gpio_bool(f.as_raw_fd())) {
        Some(raw_high) => !raw_high,
        None => true,
    }
}

pub fn probe_reverse_gpio() -> bool {
    open_gpio_input_file(HW_REVERSE_GPIO)
        .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
        .unwrap_or(false)
}

/// Hardware `DO_WDI` (`GPIO84`) watchdog kicker (`300 us` high pulse every `400 ms`).
pub struct WdiKicker {
    value_path: PathBuf,
    last_kick: Option<Instant>,
    seq: u32,
    write_failed: bool,
}

impl WdiKicker {
    pub fn open() -> Self {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_WDI_GPIO}"));
        if !dir.exists() {
            if let Err(e) = fs::write("/sys/class/gpio/export", format!("{HW_WDI_GPIO}\n")) {
                eprintln!("mzd-vip: DO_WDI gpio{HW_WDI_GPIO} export failed: {e}");
            }
        }
        if let Err(e) = fs::write(dir.join("direction"), "out\n") {
            eprintln!("mzd-vip: DO_WDI gpio{HW_WDI_GPIO} direction=out failed: {e}");
        }
        let value_path = dir.join("value");
        let mut k = Self {
            value_path,
            last_kick: None,
            seq: 0,
            write_failed: false,
        };
        let _ = k.kick_if_due();
        k
    }

    pub fn kick_if_due(&mut self) -> Option<u32> {
        let due = self.last_kick.map_or(true, |t| {
            t.elapsed() >= Duration::from_millis(u64::from(mzd_protocol::WDI_PERIOD_MS))
        });
        if !due {
            return None;
        }
        let r1 = fs::write(&self.value_path, "1\n");
        thread::sleep(Duration::from_micros(300));
        let r0 = fs::write(&self.value_path, "0\n");
        match (r1, r0) {
            (Ok(()), Ok(())) => {
                if self.write_failed {
                    eprintln!(
                        "mzd-vip: DO_WDI {} writes recovered",
                        self.value_path.display()
                    );
                    self.write_failed = false;
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                if !self.write_failed {
                    eprintln!(
                        "mzd-vip: DO_WDI {} pulse failed: {e}",
                        self.value_path.display()
                    );
                    self.write_failed = true;
                }
            }
        }
        self.last_kick = Some(Instant::now());
        self.seq = self.seq.wrapping_add(1);
        Some(self.seq)
    }
}

/// Full-duplex 20-byte Linux `/dev/spidev1.0` VIP SPI bus with interrupt-driven `GPIO42`
/// falling-edge `poll(POLLPRI)` (`cs_change = 0`).
pub struct VipSpiBus {
    file: File,
    irq_file: Option<File>,
}

impl VipSpiBus {
    pub fn open(dev: &str, irq_gpio: u32) -> Result<Self, HalError> {
        // Zero-Brick Invariant #1: SPI-NOR (`/dev/spidev0.0`, `ecspi1`) is permanently off-limits.
        // Refuse any path other than Mazda Gen-1's Renesas VIP slave `/dev/spidev1.0`.
        if dev != VIP_SPI_DEV {
            return Err(HalError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing non-VIP SPI device {dev:?} (only {VIP_SPI_DEV} is permitted)"),
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dev)?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err(HalError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{dev} is not a character device"),
            )));
        }
        let fd = file.as_raw_fd();
        let mode = VIP_SPI_MODE;
        let bpw: u8 = 8;
        let speed = VIP_SPI_SPEED_HZ;
        unsafe {
            if libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) < 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            if libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bpw) < 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            if libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
        }
        let irq_file = open_gpio_falling_irq(irq_gpio);
        if irq_file.is_none() {
            eprintln!(
                "mzd-vip: WARNING: GPIO{irq_gpio} falling-edge IRQ unavailable; VIP slave IRQ wakeups degraded"
            );
        }
        Ok(Self { file, irq_file })
    }

    #[inline]
    pub fn is_irq_low(&self) -> bool {
        self.irq_file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .map(|high| !high)
            .unwrap_or(false)
    }

    /// Wait for VIP falling-edge IRQ on `GPIO42` (`poll(POLLPRI | POLLERR)` up to `timeout_ms`).
    pub fn wait_irq(&self, timeout_ms: i32) -> bool {
        let Some(ref f) = self.irq_file else {
            thread::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
            return false;
        };
        let mut pfd = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLPRI | libc::POLLERR,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            let _ = pread_gpio_bool(f.as_raw_fd());
            if (pfd.revents & libc::POLLPRI) != 0 {
                return true;
            }
            thread::sleep(Duration::from_millis(4));
            return self.is_irq_low();
        }
        if rc == 0 {
            return self.is_irq_low();
        }
        thread::sleep(Duration::from_millis(1));
        false
    }

    pub fn transfer(&mut self, tx: &[u8; VIP_FRAME_LEN]) -> Result<[u8; VIP_FRAME_LEN], HalError> {
        let mut rx = [0u8; VIP_FRAME_LEN];
        let xfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as usize as u64,
            rx_buf: rx.as_mut_ptr() as usize as u64,
            len: VIP_FRAME_LEN as u32,
            speed_hz: VIP_SPI_SPEED_HZ,
            bits_per_word: 8,
            // Mainline Linux spidev: cs_change=0 deasserts CS cleanly after each 20-byte frame.
            cs_change: 0,
            ..Default::default()
        };
        let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &xfer) };
        if rc < 0 {
            return Err(HalError::Io(std::io::Error::last_os_error()));
        }
        Ok(rx)
    }
}
