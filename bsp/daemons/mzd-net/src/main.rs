// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone `mzd-net` entrypoint supporting `argv[0]` multi-call (`mzd-wifi-ap`,
//! `mzd-lease-sync`, `mzd-udhcpc-hook`, `default.script`) and direct subcommands
//! (`boot`, `pause`, `resume`, `status`, `lease-sync`, `post-rw-sync`, `check-early-radio`,
//! `udhcpc-hook`).

use mzd_net::ap::{pause_ap, resume_ap, status_ap};
use mzd_net::boot::boot_network;
use mzd_net::dhcp::{
    DEFAULT_DHCP_LEASES_PERSIST, DEFAULT_UDHCPD_LEASES_BIN, sync_udhcpd_leases,
    trigger_udhcpd_lease_sync,
};
use mzd_net::identity::check_early_radio;
use mzd_net::udhcpc::run_udhcpc_hook_from_env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().collect();
    let argv0 = raw
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("mzd-net");
    let args = if raw.len() > 1 { &raw[1..] } else { &[] };

    if argv0 == "mzd-lease-sync" {
        return cmd_lease_sync(args);
    }
    if argv0 == "mzd-udhcpc-hook" || argv0 == "default.script" {
        return cmd_udhcpc_hook(args);
    }
    match args.first().map(String::as_str) {
        Some("pause") => cmd_ap_action("pause", &args[1..]),
        Some("resume") => cmd_ap_action("resume", &args[1..]),
        Some("status") => cmd_ap_action("status", &args[1..]),
        Some("boot") => match boot_network() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("mzd-net boot: {e}");
                ExitCode::FAILURE
            }
        },
        Some("lease-sync") => cmd_lease_sync(&args[1..]),
        Some("udhcpc-hook") => cmd_udhcpc_hook(&args[1..]),
        Some("post-rw-sync") => match trigger_udhcpd_lease_sync() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("mzd-net post-rw-sync: {e}");
                ExitCode::FAILURE
            }
        },
        Some("check-early-radio") => {
            if check_early_radio(
                Path::new("/etc/mzd/services.d"),
                Path::new("/var/lib/bluetooth"),
            ) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("--version" | "-V") => {
            println!("mzd-net {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "usage: mzd-net <boot|pause|resume|status|lease-sync|post-rw-sync|check-early-radio|udhcpc-hook>"
            );
            ExitCode::FAILURE
        }
    }
}

fn cmd_ap_action(action: &str, args: &[String]) -> ExitCode {
    let (mut iface, mut sta_iface) = ("wlan0".to_owned(), "wlan0".to_owned());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--iface" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("mzd-wifi-ap {action}: missing value for --iface");
                    return ExitCode::FAILURE;
                };
                iface.clone_from(v);
                i += 2;
            }
            "--sta-iface" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("mzd-wifi-ap {action}: missing value for --sta-iface");
                    return ExitCode::FAILURE;
                };
                sta_iface.clone_from(v);
                i += 2;
            }
            other => {
                eprintln!("mzd-wifi-ap {action}: unknown argument `{other}`");
                return ExitCode::FAILURE;
            }
        }
    }
    let res = match action {
        "pause" => pause_ap(&iface, &sta_iface),
        "resume" => resume_ap(&iface, &sta_iface),
        _ => status_ap(&iface),
    };
    match res {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mzd-wifi-ap {action}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_lease_sync(args: &[String]) -> ExitCode {
    let lease_file = args
        .first()
        .map_or_else(|| PathBuf::from(DEFAULT_UDHCPD_LEASES_BIN), PathBuf::from);
    match sync_udhcpd_leases(
        &lease_file,
        Path::new(DEFAULT_DHCP_LEASES_PERSIST),
        Path::new("/run/mzd-init"),
        8,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mzd-lease-sync: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_udhcpc_hook(args: &[String]) -> ExitCode {
    match run_udhcpc_hook_from_env(args.first().map(String::as_str)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mzd-udhcpc-hook: {e}");
            ExitCode::FAILURE
        }
    }
}
