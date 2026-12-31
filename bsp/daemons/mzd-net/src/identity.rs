// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared MAC/PSK/DHCP validation, Mazda BT alias, Wi-Fi SSID, and declarative radio checks.

use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Deserialize)]
struct GuestDoc {
    guest: GuestName,
}
#[derive(Deserialize)]
struct GuestName {
    name: String,
}

#[derive(Deserialize)]
pub struct ServiceRadioDoc {
    #[serde(default)]
    pub early_radio: EarlyRadioDoc,
    #[serde(default)]
    pub wifi_ap: Option<WifiApVendorDoc>,
}

#[derive(Default, Deserialize)]
pub struct EarlyRadioDoc {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub require_bluez_bonded: bool,
    #[serde(default)]
    pub require_json_store: Option<String>,
}

#[derive(Deserialize)]
pub struct WifiApVendorDoc {
    pub vendor_ie: String,
}

pub fn read_no_symlink(p: &Path, max: usize) -> Option<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    f.take(max as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

pub fn read_first_line(p: &Path, max: usize) -> Option<String> {
    let b = read_no_symlink(p, max)?;
    String::from_utf8_lossy(&b)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

pub fn validate_mac(mac: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = mac.split(':');
    for dst in &mut out {
        let p = parts.next()?;
        if p.len() != 2 {
            return None;
        }
        *dst = u8::from_str_radix(p, 16).ok()?;
    }
    if parts.next().is_some() || out == [0; 6] || out == [0xFF; 6] {
        return None;
    }
    Some(out)
}

pub fn format_mac(o: [u8; 6], upper: bool) -> String {
    if upper {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            o[0], o[1], o[2], o[3], o[4], o[5]
        )
    } else {
        format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            o[0], o[1], o[2], o[3], o[4], o[5]
        )
    }
}

pub fn normalize_unicast_mac(mac: &str) -> Option<String> {
    let o = validate_mac(mac)?;
    ((o[0] & 1) == 0).then(|| format_mac(o, false))
}

pub fn validate_wifi_psk(psk: &str) -> bool {
    (8..=63).contains(&psk.len()) && psk.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

pub fn validate_ap_dhcp_ip(ip: &str) -> bool {
    ip.parse::<Ipv4Addr>()
        .is_ok_and(|a| matches!(a.octets(), [192, 168, 100, 100..=200]))
}

pub fn sanitize_single_line(raw: &str, max_len: usize) -> Option<String> {
    let s: String = raw
        .chars()
        .filter(|&c| c == '\t' || (' '..='~').contains(&c))
        .collect();
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = if collapsed.len() > max_len {
        collapsed[..max_len].trim_end()
    } else {
        &collapsed
    };
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_semver(tok: &str) -> bool {
    let s = tok.strip_prefix(['v', 'V']).unwrap_or(tok);
    s.split_once('.').is_some_and(|(a, b)| {
        !a.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().next().is_some_and(|c| c.is_ascii_digit())
    })
}

pub fn derive_mazda_name(os_name: &str, max_len: usize) -> Option<String> {
    let clean = sanitize_single_line(os_name, 128)?;
    let mut words: Vec<&str> = clean.split(' ').collect();
    while words.len() > 1 && is_semver(words[words.len() - 1]) {
        words.pop();
    }
    if words.len() > 1 && words[words.len() - 1].eq_ignore_ascii_case("os") {
        words.pop();
    }
    let base = words.join(" ");
    if base.is_empty() || base.eq_ignore_ascii_case("mazda") {
        return None;
    }
    let fmt = if base.len() > 6 && base[..6].eq_ignore_ascii_case("mazda ") {
        let rest = base[6..].trim_start();
        if rest.is_empty() {
            return None;
        }
        format!("Mazda {rest}")
    } else {
        format!("Mazda {base}")
    };
    sanitize_single_line(&fmt, max_len)
}

fn load_guest_name(etc_mzd: &Path) -> Option<String> {
    let bytes = read_no_symlink(&etc_mzd.join("guest.toml"), 64 * 1024)?;
    let doc: GuestDoc = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    sanitize_single_line(&doc.guest.name, 64)
}

pub fn resolve_bt_alias(run_init: &Path, etc_mzd: &Path) -> String {
    if let Ok(v) = std::env::var("MZD_BT_NAME")
        && let Some(c) = sanitize_single_line(&v, 64)
    {
        return c;
    }
    for p in [run_init.join("bt-name"), etc_mzd.join("bt-name")] {
        if let Some(l) = read_first_line(&p, 256)
            && let Some(c) = sanitize_single_line(&l, 64)
        {
            return c;
        }
    }
    let os_name = std::env::var("MZD_INSTALLED_OS_NAME")
        .ok()
        .and_then(|v| sanitize_single_line(&v, 64))
        .or_else(|| {
            read_first_line(&etc_mzd.join("os-name"), 256)
                .and_then(|l| sanitize_single_line(&l, 64))
        })
        .or_else(|| load_guest_name(etc_mzd));
    os_name
        .and_then(|n| derive_mazda_name(&n, 64))
        .unwrap_or_else(|| "Mazda Connect".to_owned())
}

pub fn resolve_wifi_ssid(etc_mzd: &Path, wlan_addr: &Path) -> String {
    if let Some(l) = read_first_line(&etc_mzd.join("wifi-ssid"), 128)
        && let Some(c) = sanitize_single_line(&l, 32)
    {
        return c;
    }
    let suffix = read_first_line(wlan_addr, 64)
        .and_then(|m| validate_mac(&m))
        .map(|o| format!("{:02X}{:02X}", o[4], o[5]));
    let max_base = if suffix.is_some() { 27 } else { 32 };
    let base = load_guest_name(etc_mzd)
        .and_then(|n| derive_mazda_name(&n, max_base))
        .unwrap_or_else(|| "Mazda Connect".to_owned());
    match suffix {
        Some(s) => format!("{base}-{s}"),
        None => base,
    }
}

pub fn compute_bt_mac_from_wlan_mac(wlan_mac: &str) -> Option<String> {
    let mut o = validate_mac(wlan_mac)?;
    o[0] = (o[0] | 0x02) & 0xFE;
    let [b2, b3, b4, b5] = u32::from_be_bytes([o[2], o[3], o[4], o[5]])
        .wrapping_sub(1)
        .to_be_bytes();
    let res = format_mac([o[0], o[1], b2, b3, b4, b5], true);
    validate_mac(&res).map(|_| res)
}

fn bluez_bonded_info(p: &Path) -> bool {
    read_no_symlink(p, 16 * 1024).is_some_and(|b| {
        String::from_utf8_lossy(&b)
            .lines()
            .any(|l| matches!(l.trim(), "[LinkKey]" | "Paired=true"))
    })
}

pub fn has_bonded_bluez_peer(bluez_dir: &Path) -> bool {
    let Ok(ads) = fs::read_dir(bluez_dir) else {
        return false;
    };
    for ad in ads.flatten() {
        let Ok(peers) = fs::read_dir(ad.path()) else {
            continue;
        };
        if peers
            .flatten()
            .any(|p| bluez_bonded_info(&p.path().join("info")))
        {
            return true;
        }
    }
    false
}

pub fn find_expected_bt_adapter_mac(bluez_dir: &Path, wlan_addr: &Path) -> Option<String> {
    if let Ok(rd) = fs::read_dir(bluez_dir) {
        let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        dirs.sort();
        let (mut sole, mut count) = (None, 0usize);
        for d in dirs {
            let Some(name) = d.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(o) = validate_mac(name) else {
                continue;
            };
            let upper = format_mac(o, true);
            count += 1;
            sole = Some(upper.clone());
            if fs::read_dir(&d).is_ok_and(|ps| {
                ps.flatten()
                    .any(|p| bluez_bonded_info(&p.path().join("info")))
            }) {
                return Some(upper);
            }
        }
        if count == 1
            && let Some(m) = sole
        {
            return Some(m);
        }
    }
    compute_bt_mac_from_wlan_mac(&read_first_line(wlan_addr, 64)?)
}

pub fn json_store_has_paired_mac(path: &Path) -> bool {
    let Some(bytes) = read_no_symlink(path, 256 * 1024) else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|v| json_has_mac(&v))
}

fn json_has_mac(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::String(s) => validate_mac(s).is_some(),
        serde_json::Value::Array(a) => a.iter().any(json_has_mac),
        serde_json::Value::Object(m) => m.values().any(json_has_mac),
        _ => false,
    }
}

pub fn load_service_radio_docs(services_dir: &Path) -> Vec<ServiceRadioDoc> {
    let Ok(rd) = fs::read_dir(services_dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|p| {
            let b = read_no_symlink(&p, 64 * 1024)?;
            toml::from_str::<ServiceRadioDoc>(std::str::from_utf8(&b).ok()?).ok()
        })
        .collect()
}

pub fn check_early_radio(services_dir: &Path, bluez_dir: &Path) -> bool {
    load_service_radio_docs(services_dir)
        .into_iter()
        .any(|doc| {
            doc.early_radio.enabled
                && (!doc.early_radio.require_bluez_bonded || has_bonded_bluez_peer(bluez_dir))
                && doc
                    .early_radio
                    .require_json_store
                    .as_deref()
                    .is_none_or(|p| json_store_has_paired_mac(Path::new(p)))
        })
}
