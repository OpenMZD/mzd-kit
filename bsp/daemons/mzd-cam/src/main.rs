// SPDX-License-Identifier: GPL-3.0-or-later
//! Entrypoint for `mzd-cam` (ADV7182 -> IPU2 CSI1 -> VDIC/IC -> Zero-Copy DMA-BUF / RGB565 SHM).

use mzd_cam::cli::{CliOutcome, parse_args, usage_text};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // Deliberately omit SA_RESTART so poll()/ioctl() wake immediately.
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        let _ = libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn main() -> ExitCode {
    install_signal_handlers();

    let raw_argv: Vec<String> = std::env::args().collect();
    let prog = raw_argv.first().map_or("mzd-cam", String::as_str);
    let tail = if raw_argv.len() > 1 {
        &raw_argv[1..]
    } else {
        &[]
    };

    match parse_args(tail, |k| std::env::var(k).ok()) {
        CliOutcome::Help => {
            print!("{}", usage_text(prog));
            ExitCode::SUCCESS
        }
        CliOutcome::UsageError(msg) => {
            eprintln!("{msg}");
            eprint!("{}", usage_text(prog));
            ExitCode::from(64)
        }
        CliOutcome::Run(cfg) => {
            #[cfg(target_os = "linux")]
            {
                let code = mzd_cam::runtime::run(&cfg, &raw_argv, &STOP);
                ExitCode::from(code as u8)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = cfg;
                eprintln!("V4L2_CAM_ERR: mzd-cam requires Linux V4L2/I2C");
                ExitCode::FAILURE
            }
        }
    }
}
