// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone `mzd-diag` CLI entrypoint (`--auto-scan`, `--dir <DIR>`, `--once`,
//! `--bundle-raw <OUT.tar>`).

use mzd_diag::collector::{
    FLUSH_REQ, STOP_REQ, WAKE_WR_FD, create_signal_pipe, notify_signal_wake, run_collector,
};
use mzd_diag::raw_bundle::{RawBundleConfig, write_raw_bundle};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;

extern "C" fn on_sigusr1(_: libc::c_int) {
    FLUSH_REQ.store(true, Ordering::Relaxed);
    notify_signal_wake();
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP_REQ.store(true, Ordering::Relaxed);
    notify_signal_wake();
}

fn install_signals() {
    // SAFETY: Async-signal-safe AtomicBool stores and 1-byte non-blocking pipe write (NO SA_RESTART).
    unsafe {
        let mut s1: libc::sigaction = std::mem::zeroed();
        s1.sa_sigaction = on_sigusr1 as *const () as libc::sighandler_t;
        s1.sa_flags = 0;
        libc::sigemptyset(&raw mut s1.sa_mask);
        libc::sigaction(libc::SIGUSR1, &raw const s1, std::ptr::null_mut());

        let mut st: libc::sigaction = std::mem::zeroed();
        st.sa_sigaction = on_stop as *const () as libc::sighandler_t;
        st.sa_flags = 0;
        libc::sigemptyset(&raw mut st.sa_mask);
        libc::sigaction(libc::SIGTERM, &raw const st, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &raw const st, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &raw const st, std::ptr::null_mut());
    }
}

fn require_arg<'a>(flag: &str, val: Option<&'a String>) -> Result<&'a str, String> {
    val.map(String::as_str)
        .ok_or_else(|| format!("{flag} requires an argument"))
}

fn print_usage() {
    eprintln!(
        "usage:\n  \
         mzd-diag [--auto-scan] [--dir <DIR>] [--once]\n  \
         mzd-diag --bundle-raw <OUT.tar> [--tmp-dir <DIR>] [--services-dir <DIR>] \
         [--last-shutdown-dir <DIR>] [--max-file-bytes <N>] [--mzdctl-bin <PATH>] \
         [--dmesg-file <PATH>] [--no-live]"
    );
}

enum CliAction {
    Version,
    Help,
    BundleRaw {
        out_tar: PathBuf,
        cfg: RawBundleConfig,
    },
    Collect {
        auto_scan: bool,
        once: bool,
        dir: Option<PathBuf>,
    },
}

fn parse_cli(args: &[String]) -> Result<CliAction, String> {
    let (mut auto_scan, mut once, mut dir) = (false, false, None);
    let mut bundle_raw: Option<PathBuf> = None;
    let mut bundle_cfg = RawBundleConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--auto-scan" => {
                auto_scan = true;
                i += 1;
            }
            "--once" => {
                once = true;
                i += 1;
            }
            "--dir" => {
                dir = Some(PathBuf::from(require_arg("--dir", args.get(i + 1))?));
                i += 2;
            }
            "--bundle-raw" => {
                bundle_raw = Some(PathBuf::from(require_arg("--bundle-raw", args.get(i + 1))?));
                i += 2;
            }
            "--tmp-dir" => {
                bundle_cfg.tmp_dir = PathBuf::from(require_arg("--tmp-dir", args.get(i + 1))?);
                i += 2;
            }
            "--services-dir" => {
                bundle_cfg.services_dir =
                    PathBuf::from(require_arg("--services-dir", args.get(i + 1))?);
                i += 2;
            }
            "--last-shutdown-dir" => {
                bundle_cfg.last_shutdown_dir =
                    PathBuf::from(require_arg("--last-shutdown-dir", args.get(i + 1))?);
                i += 2;
            }
            "--max-file-bytes" => {
                let raw = require_arg("--max-file-bytes", args.get(i + 1))?;
                bundle_cfg.max_file_bytes = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-file-bytes `{raw}`"))?;
                i += 2;
            }
            "--mzdctl-bin" => {
                bundle_cfg.mzdctl_bin =
                    PathBuf::from(require_arg("--mzdctl-bin", args.get(i + 1))?);
                i += 2;
            }
            "--dmesg-file" => {
                bundle_cfg.dmesg_file =
                    Some(PathBuf::from(require_arg("--dmesg-file", args.get(i + 1))?));
                i += 2;
            }
            "--no-live" => {
                bundle_cfg.include_live = false;
                i += 1;
            }
            "--version" | "-V" => return Ok(CliAction::Version),
            "--help" | "-h" => return Ok(CliAction::Help),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if let Some(out_tar) = bundle_raw {
        if auto_scan || once || dir.is_some() {
            return Err(
                "--bundle-raw cannot be combined with --auto-scan, --once, or --dir".to_owned(),
            );
        }
        Ok(CliAction::BundleRaw {
            out_tar,
            cfg: bundle_cfg,
        })
    } else {
        Ok(CliAction::Collect {
            auto_scan,
            once,
            dir,
        })
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let act = match parse_cli(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mzd-diag: {e}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };
    let (auto_scan, once, dir) = match act {
        CliAction::Version => {
            println!("mzd-diag {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        CliAction::Help => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        CliAction::BundleRaw { out_tar, cfg } => {
            return match write_raw_bundle(&out_tar, &cfg) {
                Ok(_) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("mzd-diag --bundle-raw: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        CliAction::Collect {
            auto_scan,
            once,
            dir,
        } => (auto_scan, once, dir),
    };

    let (wake_rd, wake_wr) = create_signal_pipe();
    WAKE_WR_FD.store(wake_wr, Ordering::Release);
    install_signals();
    let res = run_collector(dir, auto_scan, once, wake_rd);
    WAKE_WR_FD.store(-1, Ordering::Release);
    if wake_rd >= 0 {
        // SAFETY: Close owned read end of signal pipe.
        unsafe { libc::close(wake_rd) };
    }
    if wake_wr >= 0 {
        // SAFETY: Close owned write end of signal pipe.
        unsafe { libc::close(wake_wr) };
    }
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mzd-diag: {e}");
            ExitCode::FAILURE
        }
    }
}
