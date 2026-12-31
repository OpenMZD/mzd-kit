// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed `serde` + `toml` parsers for `/etc/mzd/guest.toml` and `/etc/mzd/services.d/*.toml`.

use crate::util::{ensure_dir, is_exec, read_file, read_first_line};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct GuestManifest {
    pub guest: GuestSection,
    #[serde(default)]
    pub runtime: GuestRuntimeSection,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuestSection {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GuestRuntimeSection {
    #[serde(default)]
    pub mzdd: Option<bool>,
}

impl GuestManifest {
    pub fn load(path: &Path) -> Option<Self> {
        let b = read_file(path, 64 * 1024).ok()?;
        let parsed: Self = toml::from_str(std::str::from_utf8(&b).ok()?).ok()?;
        parsed.validate().ok()?;
        Some(parsed)
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.guest.id.as_str();
        if id.is_empty()
            || id.len() > 64
            || matches!(id, "." | "..")
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(format!("invalid guest id {id:?}"));
        }
        if let Some(ref ep) = self.guest.entrypoint
            && (!ep.starts_with('/') || ep.contains('\0') || ep.split('/').any(|s| s == ".."))
        {
            return Err(format!("unsafe guest entrypoint {ep:?}"));
        }
        Ok(())
    }

    pub fn wants_mzdd(&self) -> bool {
        self.runtime.mzdd.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServiceManifest {
    pub service: ServiceSection,
    #[serde(default)]
    pub dirs: Vec<ServiceDirSpec>,
    #[serde(default)]
    pub early_radio: EarlyRadioSpec,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServiceSection {
    pub name: String,
    pub exec: String,
    #[serde(default)]
    pub fallback_exec: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default)]
    pub max_log_bytes: Option<u64>,
    #[serde(default)]
    pub restart: Option<String>,
    #[serde(default)]
    pub wait_for: Vec<String>,
    #[serde(default)]
    pub nice: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServiceDirSpec {
    pub path: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub skip_if_mode_matches: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EarlyRadioSpec {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TemplateVars {
    pub bt_alias: String,
    pub wifi_ssid: String,
    pub wifi_psk: String,
    pub wifi_channel: String,
    pub wlan_mac: Option<String>,
    pub bt_adapter_mac: Option<String>,
}

impl TemplateVars {
    pub fn from_runtime(run_init: &Path, wlan_addr: &Path) -> Self {
        Self {
            bt_alias: read_first_line(&run_init.join("bt-alias"), 128)
                .unwrap_or_else(|| "Mazda Connect".into()),
            wifi_ssid: read_first_line(&run_init.join("wifi-ssid"), 128)
                .unwrap_or_else(|| "Mazda Connect".into()),
            wifi_psk: read_first_line(&run_init.join("wifi-psk"), 128).unwrap_or_default(),
            wifi_channel: read_first_line(&run_init.join("wifi-channel"), 16)
                .unwrap_or_else(|| "11".into()),
            wlan_mac: read_first_line(wlan_addr, 64),
            bt_adapter_mac: read_first_line(&run_init.join("bt-adapter-mac"), 64),
        }
    }

    pub fn expand(&self, input: &str) -> Option<String> {
        match input {
            "{wlan_mac}" => return self.wlan_mac.clone(),
            "{bt_adapter_mac}" => return self.bt_adapter_mac.clone(),
            _ => {}
        }
        Some(
            input
                .replace("{bt_alias}", &self.bt_alias)
                .replace("{wifi_ssid}", &self.wifi_ssid)
                .replace("{wifi_psk}", &self.wifi_psk)
                .replace("{wifi_channel}", &self.wifi_channel)
                .replace("{wlan_mac}", self.wlan_mac.as_deref().unwrap_or(""))
                .replace(
                    "{bt_adapter_mac}",
                    self.bt_adapter_mac.as_deref().unwrap_or(""),
                ),
        )
    }
}

impl ServiceManifest {
    pub fn load_dir(dir: &Path) -> Vec<Self> {
        let Ok(rd) = fs::read_dir(dir) else {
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
            .filter_map(|p| Self::load_file(&p).ok())
            .collect()
    }

    pub fn load_file(path: &Path) -> Result<Self, String> {
        let bytes = read_file(path, 64 * 1024).map_err(|e| e.to_string())?;
        let parsed: Self = toml::from_str(std::str::from_utf8(&bytes).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.service.name.is_empty()
            || !self
                .service
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("invalid service name".into());
        }
        let check = |p: &str| {
            if !p.starts_with('/') || p.contains('\0') || p.split('/').any(|s| s == "..") {
                Err(format!("unsafe path {p:?}"))
            } else {
                Ok(())
            }
        };
        check(&self.service.exec)?;
        for fb in &self.service.fallback_exec {
            check(fb)?;
        }
        if let Some(ref l) = self.service.log_file {
            check(l)?;
        }
        for d in &self.dirs {
            check(&d.path)?;
            if d.path == "/run/mzd" || d.path.starts_with("/run/mzd/") {
                return Err(format!("dir {} violates /run/mzd quarantine", d.path));
            }
            if let Some(ref m) = d.mode {
                u32::from_str_radix(m.trim(), 8).map_err(|_| "bad octal mode".to_owned())?;
            }
        }
        Ok(())
    }

    pub fn resolve_exec(&self, root: &Path) -> Option<PathBuf> {
        std::iter::once(self.service.exec.as_str())
            .chain(self.service.fallback_exec.iter().map(String::as_str))
            .map(|p| {
                if root == Path::new("/") {
                    PathBuf::from(p)
                } else {
                    root.join(p.trim_start_matches('/'))
                }
            })
            .find(|c| is_exec(c))
    }

    pub fn prepare_dirs(&self, root: &Path) -> Result<(), String> {
        for d in &self.dirs {
            let mode =
                u32::from_str_radix(d.mode.as_deref().unwrap_or("0750").trim(), 8).unwrap_or(0o750);
            let tgt = if root == Path::new("/") {
                PathBuf::from(&d.path)
            } else {
                root.join(d.path.trim_start_matches('/'))
            };
            ensure_dir(&tgt, mode, d.skip_if_mode_matches).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn render_launch(&self, vars: &TemplateVars) -> (Vec<String>, Vec<(String, String)>) {
        let args = self
            .service
            .args
            .iter()
            .filter_map(|a| vars.expand(a))
            .collect();
        let env = self
            .env
            .iter()
            .filter_map(|(k, v)| vars.expand(v).map(|ev| (k.clone(), ev)))
            .collect();
        (args, env)
    }

    /// Verify all declarative `[service] wait_for` prerequisites are present before launch.
    pub fn wait_for_ready(&self, run_init: &Path, wlan_addr: &Path) -> bool {
        self.service.wait_for.iter().all(|tok| match tok.as_str() {
            "wlan_mac" => read_first_line(wlan_addr, 64).is_some(),
            "wifi_channel" => read_first_line(&run_init.join("wifi-channel"), 16).is_some(),
            "wifi_psk" => read_first_line(&run_init.join("wifi-psk"), 128).is_some(),
            "bt_alias" => read_first_line(&run_init.join("bt-alias"), 128).is_some(),
            "wifi_ssid" => read_first_line(&run_init.join("wifi-ssid"), 128).is_some(),
            "bt_adapter_mac" => read_first_line(&run_init.join("bt-adapter-mac"), 64).is_some(),
            p if p.starts_with('/') => Path::new(p).exists(),
            _ => true,
        })
    }
}
