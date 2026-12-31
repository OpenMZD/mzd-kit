// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone `mzd-diag` CLI entrypoint (`--auto-scan`, `--dir <DIR>`, `--once`).

use mzd_diag::collector::{FLUSH_REQ, STOP_REQ, run_collector};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;

extern "C" fn on_sigusr1(_: libc::c_int) {
    FLUSH_REQ.store(true, Ordering::Relaxed);
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP_REQ.store(true, Ordering::Relaxed);
}

fn install_signals() {
    // SAFETY: Async-signal-safe AtomicBool writes only.
    unsafe {
        let mut s1: libc::sigaction = std::mem::zeroed();
        s1.sa_sigaction = on_sigusr1 as *const () as libc::sighandler_t;
        s1.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut s1.sa_mask);
        libc::sigaction(libc::SIGUSR1, &raw const s1, std::ptr::null_mut());

        let mut st: libc::sigaction = std::mem::zeroed();
        st.sa_sigaction = on_stop as *const () as libc::sighandler_t;
        st.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut st.sa_mask);
        libc::sigaction(libc::SIGTERM, &raw const st, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &raw const st, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &raw const st, std::ptr::null_mut());
    }
}

fn main() -> ExitCode {
    install_signals();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut auto_scan, mut once, mut dir) = (false, false, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--auto-scan" => auto_scan = true,
            "--once" => once = true,
            "--dir" => {
                if let Some(v) = args.get(i + 1) {
                    dir = Some(PathBuf::from(v));
                    i += 2;
                    continue;
                }
            }
            "--version" | "-V" => {
                println!("mzd-diag {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
        i += 1;
    }
    match run_collector(dir, auto_scan, once) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mzd-diag: {e}");
            ExitCode::FAILURE
        }
    }
}
