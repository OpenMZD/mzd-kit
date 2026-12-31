// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted `--stdin-keys --no-hw-io` DRM prompt runner (`mzd-boot usb-prompt`).

use super::drm_display::DrmDumbDisplay;
use super::linux_ffi::{
    fcntl, poll, read, PollFd, F_GETFL, F_SETFL, O_NONBLOCK, POLLERR, POLLHUP, POLLIN,
};
use super::{prompt_action_to_exit_code, EXIT_PREEMPTED};
use crate::render::{render_menu, Canvas};
use crate::state::{parse_stdin_key_byte, MenuState};
use std::ffi::c_void;
use std::os::unix::io::RawFd;
use std::path::Path;

pub(super) fn run_hosted_usb_prompt_drm(
    state: &mut MenuState,
    drm_device: Option<&Path>,
) -> Result<u8, String> {
    let mut disp = DrmDumbDisplay::open(drm_device)?;
    let mut canvas = Canvas::new();
    render_menu(state, &mut canvas);
    disp.present(&canvas, None)?; // mzdd owns LVDS backlight in hosted mode!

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
                    disp.present(&canvas, None)?;
                }
            }
        }
    }
}
