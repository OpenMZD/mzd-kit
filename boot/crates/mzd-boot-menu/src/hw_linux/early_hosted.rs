// SPDX-License-Identifier: GPL-3.0-or-later
//! Fast early-boot trigger check (0 ms DRM overhead) and hosted `--stdin-keys --no-hw-io`
//! DRM prompt runner.

use super::drm_display::DrmDumbDisplay;
use super::gpio_lvds::kick_hw_wdi;
use super::linux_ffi::{
    fcntl, poll, read, PollFd, F_GETFL, F_SETFL, O_NONBLOCK, POLLERR, POLLHUP, POLLIN,
};
use super::usb_scanner::{LiveUsbScanner, UsbScanEvent};
use super::vip_io::{VipIrqPin, VipSpiDevice};
use super::vip_protocol::{
    VipMenuLink, VIP_FRAME_IDLE, VIP_FRAME_LEN, VIP_IRQ_ALIASES, VIP_IRQ_GPIO,
};
use super::{prompt_action_to_exit_code, EXIT_PREEMPTED};
use crate::render::{render_menu, Canvas};
use crate::state::{parse_stdin_key_byte, MenuState, UsbBundleInfo};
use std::ffi::c_void;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn check_early_boot_trigger_linux(
    probe_ms: u64,
) -> Result<(bool, Option<UsbBundleInfo>), String> {
    // 1. Instant removable USB check (< 0.2 ms when no /sys/block/sd* exists; keeps DO_WDI fed
    //    on slow USB sticks while verifying!)
    let mut scanner = LiveUsbScanner::new();
    let mut last_wdi = Instant::now();
    let usb_ev = scanner.poll_with_keepalive(None, || {
        let now = Instant::now();
        if now.saturating_duration_since(last_wdi) >= Duration::from_millis(350) {
            kick_hw_wdi();
            last_wdi = now;
        }
    });
    if let Some(UsbScanEvent::Inserted { info, .. }) = usb_ev {
        // Unmount cleanly here; menu will remount on entry.
        return Ok((true, Some(*info)));
    }

    // 2. Fast VIP SPI Back-held check (zero DRM touched!)
    let vip_irq = VipIrqPin::open_at(Path::new("/sys/class/gpio"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
    let Ok(spi) = VipSpiDevice::open() else {
        return Ok((false, None));
    };
    let mut link = VipMenuLink::new();
    let mut events = Vec::new();
    let mut rx = [0u8; VIP_FRAME_LEN];
    let deadline = Instant::now() + Duration::from_millis(probe_ms);
    let max_instant = if vip_irq.is_asserted() { 32 } else { 10 };

    // Send verified live-silicon minimal handshake (`0x0002` + `0x0160` + `0x0030`) so VIP
    // enables RX edge-only Commander Back (`0x00b3 [0x01]` / dev `0x009b [0x01]`) events.
    link.enqueue_early_probe_handshake();
    let mut xfers = 0usize;
    loop {
        let (tx, sd) = link.next_tx_frame();
        if spi.xfer(&tx, &mut rx, link.cs_change) {
            link.on_rx_frame(&rx, sd, &mut events);
        }
        xfers += 1;
        if link.back_pressed_seen {
            return Ok((true, None));
        }
        if probe_ms == 0 {
            if xfers >= max_instant && !vip_irq.is_asserted() {
                break;
            }
            if xfers >= 36 {
                break;
            }
        } else if Instant::now() >= deadline {
            break;
        } else if !vip_irq.is_asserted() && tx == VIP_FRAME_IDLE {
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok((false, None))
}

pub(super) fn run_hosted_usb_prompt_drm(
    state: &mut MenuState,
    drm_device: Option<&Path>,
) -> Result<u8, String> {
    let mut disp = DrmDumbDisplay::open(drm_device)?;
    let mut canvas = Canvas::new();
    render_menu(state, &mut canvas);
    disp.present(&canvas, false)?; // mzdd owns LVDS backlight in hosted mode!

    let stdin_fd: RawFd = 0;
    // SAFETY: Standard fcntl F_GETFL/F_SETFL on stdin fd 0.
    unsafe {
        let flags = fcntl(stdin_fd, F_GETFL);
        if flags >= 0 {
            let _ = fcntl(stdin_fd, F_SETFL, flags | O_NONBLOCK);
        }
    }

    let mut buf = [0u8; 32];
    loop {
        let mut pfd = PollFd {
            fd: stdin_fd,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: Valid stack PollFd.
        let prc = unsafe { poll(&mut pfd, 1, 250) };
        if prc <= 0 {
            continue;
        }
        if (pfd.revents & (POLLHUP | POLLERR)) != 0 && (pfd.revents & POLLIN) == 0 {
            return Ok(EXIT_PREEMPTED);
        }
        if (pfd.revents & POLLIN) != 0 {
            // SAFETY: Valid stack buffer and stdin fd.
            let n = unsafe { read(stdin_fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n == 0 {
                return Ok(EXIT_PREEMPTED);
            }
            if n > 0 {
                let mut dirty = false;
                for &b in &buf[..n as usize] {
                    if let Some(ev) = parse_stdin_key_byte(b) {
                        let act = state.handle_input(ev);
                        dirty = true;
                        if let Some(code) = prompt_action_to_exit_code(&act) {
                            return Ok(code);
                        }
                    }
                }
                if dirty {
                    render_menu(state, &mut canvas);
                    disp.present(&canvas, false)?;
                }
            }
        }
    }
}
