// SPDX-License-Identifier: GPL-3.0-or-later
//! BusyBox `udhcpc` DHCPv4 client hook replacing legacy `udhcpc-default.script`.
//!
//! Invoked via `argv[0]` symlinks (`/usr/share/udhcpc/default.script`,
//! `/etc/udhcpc/default.script`, `/usr/sbin/mzd-udhcpc-hook`) or explicitly as
//! `mzd-net udhcpc-hook <deconfig|bound|renew>`.

use crate::ap::{run_quiet, validate_iface_name};
use crate::dhcp::write_atomic;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;

pub const DEFAULT_UDHCPC_RESOLV_CONF: &str = "/run/mzd-init/resolv.conf";
const MAX_DEFAULT_ROUTE_DELETES: usize = 8;
const MAX_DNS_SERVERS: usize = 3;

#[derive(Debug, Clone)]
pub struct UdhcpcEnv<'a> {
    pub interface: &'a str,
    pub ip: Option<&'a str>,
    pub mask: Option<&'a str>,
    pub subnet: Option<&'a str>,
    pub broadcast: Option<&'a str>,
    pub router: Option<&'a str>,
    pub dns: Option<&'a str>,
    pub resolv_conf_path: &'a Path,
}

/// Pure, validated DHCPv4 `bound` / `renew` network plan derived from `udhcpc` environment vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdhcpcBoundPlan {
    pub interface: String,
    pub cidr: String,
    pub broadcast: Option<Ipv4Addr>,
    pub routers: Vec<Ipv4Addr>,
}

/// Convert a dotted-quad IPv4 netmask (e.g. `255.255.255.0`) to a CIDR prefix (`0..=32`).
/// Rejects non-contiguous masks (e.g. `255.0.255.0`).
pub fn parse_subnet_prefix(subnet: &str) -> Option<u8> {
    let bits = u32::from(subnet.trim().parse::<Ipv4Addr>().ok()?);
    let ones = bits.leading_ones();
    let expected = if ones == 0 { 0 } else { !0u32 << (32 - ones) };
    (bits == expected).then_some(ones as u8)
}

/// Parse up to 3 valid IPv4 nameserver addresses from a whitespace-delimited `dns` env var.
pub fn parse_dns_servers(raw: &str) -> Vec<Ipv4Addr> {
    raw.split_ascii_whitespace()
        .filter_map(|tok| tok.parse::<Ipv4Addr>().ok())
        .take(MAX_DNS_SERVERS)
        .collect()
}

/// Remove `rc_path` only if it exists as a regular non-symlink file.
pub fn clear_resolv_conf(rc_path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(rc_path)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let _ = fs::remove_file(rc_path);
    }
}

/// Atomically write IPv4 `nameserver` lines into `rc_path` (mode `0644`), refusing symlink
/// targets or symlink parent directories. Clears `rc_path` when no valid servers remain.
pub fn write_resolv_conf(rc_path: &Path, dns_raw: Option<&str>) -> Result<(), String> {
    let servers = dns_raw.map(parse_dns_servers).unwrap_or_default();
    if servers.is_empty() {
        clear_resolv_conf(rc_path);
        return Ok(());
    }
    let Some(parent) = rc_path.parent() else {
        return Err(format!(
            "resolv.conf path has no parent: {}",
            rc_path.display()
        ));
    };
    if !parent.as_os_str().is_empty() {
        let _ = fs::create_dir_all(parent);
        let pmeta =
            fs::symlink_metadata(parent).map_err(|e| format!("stat {}: {e}", parent.display()))?;
        if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
            return Err(format!(
                "refusing symlink or non-directory resolv.conf parent: {}",
                parent.display()
            ));
        }
    }
    if let Ok(meta) = fs::symlink_metadata(rc_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing symlink resolv.conf: {}",
            rc_path.display()
        ));
    }
    let mut body = String::new();
    for ns in servers {
        body.push_str(&format!("nameserver {ns}\n"));
    }
    write_atomic(rc_path, body.as_bytes(), 0o644)
        .map_err(|e| format!("write {}: {e}", rc_path.display()))
}

fn resolve_prefix_len(mask: Option<&str>, subnet: Option<&str>) -> Result<u8, String> {
    if let Some(m) = mask.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(p) = m.parse::<u8>()
        && p <= 32
    {
        return Ok(p);
    }
    if let Some(s) = subnet.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_subnet_prefix(s).ok_or_else(|| format!("invalid subnet mask `{s}`"));
    }
    Ok(24)
}

/// Validate `udhcpc` `bound`/`renew` environment variables into a structured [`UdhcpcBoundPlan`].
pub fn plan_udhcpc_bound(env: &UdhcpcEnv<'_>) -> Result<UdhcpcBoundPlan, String> {
    if !validate_iface_name(env.interface) {
        return Err(format!("invalid interface name `{}`", env.interface));
    }
    let ip_raw = env
        .ip
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing udhcpc ip env var".to_string())?;
    let ip_addr: Ipv4Addr = ip_raw
        .parse()
        .map_err(|_| format!("invalid udhcpc ip `{ip_raw}`"))?;
    let prefix = resolve_prefix_len(env.mask, env.subnet)?;
    let broadcast = env
        .broadcast
        .map(str::trim)
        .and_then(|b| b.parse::<Ipv4Addr>().ok());
    let routers = env
        .router
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.split_ascii_whitespace()
                .filter_map(|tok| tok.parse::<Ipv4Addr>().ok())
                .collect()
        })
        .unwrap_or_default();
    Ok(UdhcpcBoundPlan {
        interface: env.interface.to_owned(),
        cidr: format!("{ip_addr}/{prefix}"),
        broadcast,
        routers,
    })
}

fn clear_default_routes(iface: &str) {
    let ip_bin = Path::new("ip");
    for _ in 0..MAX_DEFAULT_ROUTE_DELETES {
        if !run_quiet(ip_bin, &["-4", "route", "del", "default", "dev", iface]) {
            break;
        }
    }
}

/// Apply a BusyBox `udhcpc` event (`deconfig`, `bound`, `renew`) directly via `ip`.
pub fn run_udhcpc_hook(action: &str, env: &UdhcpcEnv<'_>) -> Result<(), String> {
    if action.is_empty() || env.interface.is_empty() {
        return Ok(());
    }
    if !validate_iface_name(env.interface) {
        return Err(format!("invalid interface name `{}`", env.interface));
    }
    let ip_bin = Path::new("ip");
    match action {
        "deconfig" => {
            clear_default_routes(env.interface);
            let _ = run_quiet(ip_bin, &["-4", "addr", "flush", "dev", env.interface]);
            let _ = run_quiet(ip_bin, &["link", "set", "dev", env.interface, "up"]);
            clear_resolv_conf(env.resolv_conf_path);
            Ok(())
        }
        "bound" | "renew" => {
            let plan = plan_udhcpc_bound(env)?;
            let _ = run_quiet(ip_bin, &["-4", "addr", "flush", "dev", &plan.interface]);
            let addr_ok = if let Some(bc) = plan.broadcast {
                let bc_s = bc.to_string();
                run_quiet(
                    ip_bin,
                    &[
                        "-4",
                        "addr",
                        "add",
                        &plan.cidr,
                        "broadcast",
                        &bc_s,
                        "dev",
                        &plan.interface,
                    ],
                )
            } else {
                run_quiet(
                    ip_bin,
                    &["-4", "addr", "add", &plan.cidr, "dev", &plan.interface],
                )
            };
            if !addr_ok {
                return Err(format!(
                    "ip -4 addr add {} dev {} failed",
                    plan.cidr, plan.interface
                ));
            }
            let _ = run_quiet(ip_bin, &["link", "set", "dev", &plan.interface, "up"]);

            if !plan.routers.is_empty() {
                clear_default_routes(&plan.interface);
                for gw in &plan.routers {
                    let gw_s = gw.to_string();
                    if run_quiet(
                        ip_bin,
                        &[
                            "-4",
                            "route",
                            "add",
                            "default",
                            "via",
                            &gw_s,
                            "dev",
                            &plan.interface,
                        ],
                    ) {
                        break;
                    }
                }
            }
            write_resolv_conf(env.resolv_conf_path, env.dns)
        }
        _ => Ok(()),
    }
}

/// Entrypoint reading BusyBox `udhcpc` environment variables and invoking `ip`.
pub fn run_udhcpc_hook_from_env(action: Option<&str>) -> Result<(), String> {
    let action = action.unwrap_or("");
    let iface = std::env::var("interface").unwrap_or_default();
    let ip = std::env::var("ip").ok();
    let mask = std::env::var("mask").ok();
    let subnet = std::env::var("subnet").ok();
    let broadcast = std::env::var("broadcast").ok();
    let router = std::env::var("router").ok();
    let dns = std::env::var("dns").ok();
    let rc_path = std::env::var("MZD_UDHCPC_RESOLV_CONF")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_UDHCPC_RESOLV_CONF.to_owned());
    let env = UdhcpcEnv {
        interface: &iface,
        ip: ip.as_deref(),
        mask: mask.as_deref(),
        subnet: subnet.as_deref(),
        broadcast: broadcast.as_deref(),
        router: router.as_deref(),
        dns: dns.as_deref(),
        resolv_conf_path: Path::new(&rc_path),
    };
    run_udhcpc_hook(action, &env)
}
