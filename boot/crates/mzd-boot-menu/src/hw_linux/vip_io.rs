// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware VIP IRQ GPIO reader and Linux `/dev/spidev1.0` transport.

#[cfg(unix)]
use super::gpio_lvds::{find_exported_sysfs_gpio_dir, write_existing_sysfs_attr};
#[cfg(unix)]
use std::path::Path;

/// Pre-opened sysfs GPIO input pin for `VIP_IRQ` (`gpio42`), reading via zero-alloc `pread`
/// (`FileExt::read_at` at offset 0) with zero `open()`/`close()` syscalls per SPI frame.
///
/// Degrades cleanly to `is_asserted() == false` (0 syscalls) when Stock `3.0.35` leaves `gpio42`
/// unexported, while honoring sibling `active_low` polarity if a named alias or Linux 7 sysfs
/// node is present.
#[cfg(unix)]
pub struct VipIrqPin {
    file: Option<std::fs::File>,
    asserted_byte: u8,
}

#[cfg(unix)]
impl VipIrqPin {
    /// Resolve (exporting once if needed), configure `direction = in`, and pre-open `value` under
    /// `sys_gpio_root`. Logs `MZD_BOOT_GPIO_IN_WARN` once if missing or unreadable.
    pub fn open_at(sys_gpio_root: &Path, gpio: u32, aliases: &[&str]) -> Self {
        let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
            Some(d) => d,
            None => {
                let payload = format!("{gpio}\n");
                let _ =
                    write_existing_sysfs_attr(&sys_gpio_root.join("export"), payload.as_bytes());
                match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
                    Some(d) => d,
                    None => {
                        eprintln!("MZD_BOOT_GPIO_IN_WARN: gpio{gpio} missing after export");
                        return Self {
                            file: None,
                            asserted_byte: b'0',
                        };
                    }
                }
            }
        };
        let dir_attr = dir.join("direction");
        if dir_attr.exists() {
            if let Err(e) = write_existing_sysfs_attr(&dir_attr, b"in\n") {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: {}: {e}", dir.display());
            }
        }
        // Raw hardware `GPIO42` (`VIP_IRQ`) is active-LOW (`0` = asserted). If a boardfile alias
        // sets sysfs `active_low = 1`, the kernel inverts `value` so `1` = asserted.
        let asserted_byte = if std::fs::read_to_string(dir.join("active_low"))
            .ok()
            .is_some_and(|s| s.trim() == "1")
        {
            b'1'
        } else {
            b'0'
        };
        let val_path = dir.join("value");
        if std::fs::symlink_metadata(&val_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            eprintln!(
                "MZD_BOOT_GPIO_IN_WARN: refusing symlink {}",
                val_path.display()
            );
            return Self {
                file: None,
                asserted_byte,
            };
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "linux")]
        {
            use super::linux_ffi::{O_CLOEXEC, O_NOFOLLOW};
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(O_NOFOLLOW | O_CLOEXEC);
        }
        match opts.open(&val_path) {
            Ok(file) => Self {
                file: Some(file),
                asserted_byte,
            },
            Err(e) => {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: open {}: {e}", val_path.display());
                Self {
                    file: None,
                    asserted_byte,
                }
            }
        }
    }

    /// Return `true` iff the cached sysfs `value` file is present and reads as asserted.
    /// Costs `0` syscalls when `VIP_IRQ` is unexported, and `1` zero-alloc `pread` otherwise.
    #[inline]
    pub fn is_asserted(&self) -> bool {
        use std::os::unix::fs::FileExt;
        let Some(ref f) = self.file else {
            return false;
        };
        let mut buf = [0u8; 8];
        f.read_at(&mut buf, 0)
            .ok()
            .is_some_and(|n| n > 0 && buf[0] == self.asserted_byte)
    }

    /// Return `true` iff a live sysfs `value` fd is cached.
    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }
}

#[cfg(target_os = "linux")]
mod linux_spi {
    use super::super::linux_ffi::{
        ioctl, SpiIocTransfer, O_CLOEXEC, O_NOFOLLOW, SPI_IOC_MESSAGE_1, SPI_IOC_WR_BITS_PER_WORD,
        SPI_IOC_WR_MAX_SPEED_HZ, SPI_IOC_WR_MODE,
    };
    use super::super::vip_protocol::{
        validate_vip_spi_dev, VIP_FRAME_LEN, VIP_SPI_DEV, VIP_SPI_MODE, VIP_SPI_SPEED_HZ,
    };
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    pub(in crate::hw_linux) struct VipSpiDevice {
        file: File,
    }

    impl VipSpiDevice {
        pub(in crate::hw_linux) fn open() -> Result<Self, String> {
            validate_vip_spi_dev(VIP_SPI_DEV)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_CLOEXEC)
                .open(VIP_SPI_DEV)
                .map_err(|e| format!("open {VIP_SPI_DEV}: {e}"))?;
            let fd = file.as_raw_fd();
            let mode = VIP_SPI_MODE;
            let bits: u8 = 8;
            let speed = VIP_SPI_SPEED_HZ;
            // SAFETY: Valid spidev fd and correctly sized UAPI pointers.
            unsafe {
                if ioctl(fd, SPI_IOC_WR_MODE, &mode) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MODE({mode}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_BITS_PER_WORD, &bits) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_BITS_PER_WORD({bits}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ, &speed) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MAX_SPEED_HZ({speed}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(Self { file })
        }

        pub(in crate::hw_linux) fn xfer(
            &self,
            tx: &[u8; VIP_FRAME_LEN],
            rx: &mut [u8; VIP_FRAME_LEN],
            cs_change: u8,
        ) -> bool {
            let tr = SpiIocTransfer {
                tx_buf: tx.as_ptr() as u64,
                rx_buf: rx.as_mut_ptr() as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                bits_per_word: 8,
                cs_change,
                ..Default::default()
            };
            // SAFETY: Valid spidev fd and 20-byte TX/RX buffers alive across ioctl.
            unsafe { ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1, &tr) >= 0 }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux_spi::VipSpiDevice;
