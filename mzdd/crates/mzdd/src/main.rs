// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdd` — Lean ARMv7 Mazda Connect Gen-1 Hardware & Safety Daemon.
//!
//! Startup order (`< 20 ms`, target `< 5 ms`):
//! 1. Synchronously probe `GPIO43` (`DI_VIP_SHIFTR`) + `GPIO106` (`DI_ACC_SENSE`) + stock backup.
//! 2. Immediately create & map `/run/mzd/state.shm` (`MZDS` 64 B seqlock, `0640`) and bind
//!    `/run/mzd/input.sock` (`0660`, 16 B binary) + `/run/mzd/hal.sock` (`0660`, binary C-ABI + TLV)
//!    BEFORE VIP SPI or LVDS UART1 settle.
//! 3. Spawn background hardware threads (`mzd-rev-gpio` zero-alloc `pread`, `mzd-vip` SPI +
//!    `400 ms DO_WDI` + cold-boot handshake + `5 s` ATOD battery poll `0x0080 [0x03]`, `mzd-lvds`
//!    100 Hz RT UART1, `mzd-alsa` coalescing worker, `mzd-rds` UART5 RS-485, dormant
//!    `mzd-drm-failover`) waking the persistent 1-syscall `epoll` reactor via `eventfd`.
//! 4. `0x0F00 CmdSimInject` ALWAYS fails closed with `AckStatus::Unsupported`.

mod bluez_dbus;
mod boot_prompt;
mod bt_worker;
mod camera_diag;
mod cli;
mod drm_failover;
mod inbox;
mod lifecycle;
mod lvds_sync;
mod path_a;
mod reactor;
mod runtime_workers;
mod startup;
mod teardown;
mod usb_probe;
mod workers;

#[cfg(test)]
mod tests;

use mzd_protocol::CAM_SHM_FILE;
use std::sync::atomic::{AtomicBool, Ordering};

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
}

/// One-shot, read-only init helper. Does not initialize any hardware or IPC.
fn print_camera_boot_mode() -> std::io::Result<()> {
    println!(
        "{}",
        cli::resolve_camera_boot_mode(&cli::default_prefs_file())?
    );
    Ok(())
}

fn main() {
    if std::env::args_os().skip(1).eq(["--camera-boot-mode"]) {
        if let Err(e) = print_camera_boot_mode() {
            eprintln!("mzdd: cannot load camera boot mode: {e}");
            std::process::exit(1);
        }
        return;
    }
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let cli = cli::parse_args();
    let cam_shm_path = cli.run_dir.join(CAM_SHM_FILE);
    reactor::run(cli, cam_shm_path, &SHUTDOWN_FLAG);
}
