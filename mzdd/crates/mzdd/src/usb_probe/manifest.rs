// SPDX-License-Identifier: GPL-3.0-or-later
//! USB OS bundle verification metadata & booted-OS identity matching.

use super::json::{parse_json, JsonVal};
use super::{
    has_zip_local_header_magic, is_safe_bundle_rel_path, is_valid_sha256_hex, read_regular_bounded,
    DEFAULT_GUEST_TOML_FILE, DEFAULT_P3_BOOTED_FILE,
};
use mzd_protocol::UsbBundleInfo;
use std::path::Path;
use std::process::{Command, Stdio};

const MAX_VERIFY_JSON_BYTES: usize = 64 * 1024;

/// Verified removable USB OS bundle metadata combining the wire-facing [`UsbBundleInfo`] with
/// OS identity metadata for booted-OS self-popup suppression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUsbBundle {
    pub info: UsbBundleInfo,
    /// Optional canonical OS identifier (`id`) reported by `mzd-boot verify-bundle --json`.
    pub id: Option<String>,
    /// Optional `rootfs.tar` SHA-256 hex digest reported by `mzd-boot verify-bundle --json`.
    pub rootfs_tar_sha256: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub kernel_rel_path: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub dtb_rel_path: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub dtb_sha256: String,
    pub initramfs_rel_path: Option<String>,
    pub initramfs_sha256: Option<String>,
    /// Non-`None` when `mzd-boot verify-bundle --json` reports that the initramfs is live-only
    /// (e.g. gzip/lz4) and cannot be extracted into permanent eMMC OS storage.
    pub initramfs_install_error: Option<String>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub cmdline: Option<String>,
}

/// Cryptographic identity of the currently booted installed OS used to suppress redundant USB
/// prompts when the attached USB stick matches the exact OS already running (`id`, `version`,
/// `rootfs_tar_sha256`). Missing or incomplete metadata always fails open to prompting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootedOsIdentity {
    pub id: Option<String>,
    pub version: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
}

impl BootedOsIdentity {
    pub fn load_default() -> Self {
        Self::load_from_paths(
            Path::new(DEFAULT_P3_BOOTED_FILE),
            Path::new(DEFAULT_GUEST_TOML_FILE),
        )
    }

    pub fn load_from_paths(p3_booted_path: &Path, guest_toml_path: &Path) -> Self {
        let mut out = Self::default();
        if let Ok(raw) = read_regular_text_bounded(p3_booted_path, 8 * 1024) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let Some((key, val)) = trimmed.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                let val = unquote_simple(val.trim());
                if val.is_empty() {
                    continue;
                }
                match key {
                    "OS_ID" | "os_id" => out.id = Some(val.to_owned()),
                    "OS_VERSION" | "os_version" => out.version = Some(val.to_owned()),
                    "ROOTFS_TAR_SHA256" | "rootfs_tar_sha256" if is_valid_sha256_hex(val) => {
                        out.rootfs_tar_sha256 = Some(val.to_ascii_lowercase());
                    }
                    _ => {}
                }
            }
        }
        if out.id.is_none() || out.version.is_none() {
            if let Ok(raw) = read_regular_text_bounded(guest_toml_path, 32 * 1024) {
                let (gid, gver) = parse_guest_toml_id_and_version(&raw);
                if out.id.is_none() {
                    out.id = gid;
                }
                if out.version.is_none() {
                    out.version = gver;
                }
            }
        }
        out
    }

    /// Returns `true` ONLY when all three fields (`id`, `version`, `rootfs_tar_sha256`) are
    /// non-empty on both the booted OS and the verified USB bundle and match exactly.
    pub fn matches_bundle(&self, bundle: &VerifiedUsbBundle) -> bool {
        let (Some(boot_id), Some(boot_ver), Some(boot_sha)) = (
            self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            self.version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            self.rootfs_tar_sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| is_valid_sha256_hex(s)),
        ) else {
            return false;
        };
        let (Some(usb_id), Some(usb_ver), Some(usb_sha)) = (
            bundle
                .id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            Some(bundle.info.version.trim()).filter(|s| !s.is_empty()),
            bundle
                .rootfs_tar_sha256
                .as_deref()
                .or(bundle.initramfs_sha256.as_deref())
                .map(str::trim)
                .filter(|s| is_valid_sha256_hex(s)),
        ) else {
            return false;
        };
        boot_id == usb_id && boot_ver == usb_ver && boot_sha.eq_ignore_ascii_case(usb_sha)
    }
}

fn read_regular_text_bounded(path: &Path, max_bytes: usize) -> Result<String, String> {
    let bytes = read_regular_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

fn unquote_simple(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

fn parse_guest_toml_id_and_version(raw: &str) -> (Option<String>, Option<String>) {
    let mut in_guest = false;
    let mut id: Option<String> = None;
    let mut version: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            in_guest = header == "[guest]";
            continue;
        }
        if !in_guest {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key != "id" && key != "version" {
            continue;
        }
        let val = val.trim();
        let extracted = if let Some(rest) = val.strip_prefix('"') {
            let mut s = String::new();
            let mut esc = false;
            for ch in rest.chars() {
                if esc {
                    s.push(ch);
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    break;
                } else {
                    s.push(ch);
                }
            }
            s
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("").to_owned()
        } else {
            val.split('#').next().unwrap_or("").trim().to_owned()
        };
        let clean = extracted.trim();
        if clean.is_empty() {
            continue;
        }
        if key == "id" && id.is_none() {
            id = Some(clean.to_owned());
        } else if key == "version" && version.is_none() {
            version = Some(clean.to_owned());
        }
    }
    (id, version)
}

/// Invoke `<mzd_boot_bin> verify-bundle --bundle <bundle_path> --json` and parse its output.
pub fn verify_bundle_file(
    mzd_boot_bin: &Path,
    bundle_path: &Path,
    can_install: bool,
) -> Option<VerifiedUsbBundle> {
    if !mzd_boot_bin.is_file() || !has_zip_local_header_magic(bundle_path) {
        return None;
    }
    let output = Command::new(mzd_boot_bin)
        .args(["verify-bundle", "--bundle"])
        .arg(bundle_path)
        .arg("--json")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > MAX_VERIFY_JSON_BYTES {
        return None;
    }
    let json_text = std::str::from_utf8(&output.stdout).ok()?;
    parse_verify_bundle_json(json_text, bundle_path, can_install)
}

struct ParsedArtifact<B> {
    rel_path: String,
    bytes: B,
    sha256: String,
}

fn parse_artifact_with_bytes<B>(
    node: &JsonVal,
    parse_bytes: impl FnOnce(&JsonVal) -> Option<B>,
) -> Option<ParsedArtifact<B>> {
    let rel_path = node.get_str("path")?.to_owned();
    if !is_safe_bundle_rel_path(&rel_path) {
        return None;
    }
    let bytes = parse_bytes(node)?;
    let sha256 = node.get_str("sha256")?.to_ascii_lowercase();
    if !is_valid_sha256_hex(&sha256) {
        return None;
    }
    Some(ParsedArtifact {
        rel_path,
        bytes,
        sha256,
    })
}

fn parse_required_artifact(node: &JsonVal) -> Option<ParsedArtifact<u32>> {
    parse_artifact_with_bytes(node, |n| u32::try_from(n.get_u64("bytes")?).ok())
}

fn parse_dtb_artifact(node: &JsonVal) -> Option<ParsedArtifact<u64>> {
    parse_artifact_with_bytes(node, |n| Some(n.get_u64("bytes").unwrap_or(0)))
}

fn parse_bundle_name(root: &JsonVal) -> String {
    let name_explicit = root.get("name_explicit").and_then(|v| match v {
        JsonVal::Bool(b) => Some(*b),
        _ => None,
    });
    if name_explicit == Some(false) {
        return String::new();
    }
    let raw = root
        .get_str("name")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if raw == "<unnamed>" {
        String::new()
    } else {
        raw
    }
}

/// Parse `mzd-boot verify-bundle --bundle <FILE.mzd> --json` output without `serde`.
pub fn parse_verify_bundle_json(
    json_text: &str,
    bundle_path: &Path,
    can_install: bool,
) -> Option<VerifiedUsbBundle> {
    let root = parse_json(json_text)?;
    if root.get_str("status")? != "BUNDLE_VERIFY_OK" {
        return None;
    }
    let schema = u8::try_from(root.get_u64("schema")?).ok()?;
    if schema == 0 {
        return None;
    }
    let board = root.get_str("board")?.trim().to_owned();
    if board.is_empty() {
        return None;
    }

    let kernel = parse_required_artifact(root.get("kernel")?)?;
    let dtb = parse_dtb_artifact(root.get("dtb")?)?;
    let initramfs = match root.get("initramfs") {
        Some(v) if !v.is_null() => Some(parse_required_artifact(v)?),
        _ => None,
    };

    let kexec_mod_bytes = root
        .get("kexec_module")
        .and_then(|v| v.get_u64("bytes"))
        .unwrap_or(0);
    let initramfs_bytes = initramfs.as_ref().map_or(0u32, |a| a.bytes);
    let total_u64 = u64::from(kernel.bytes)
        .saturating_add(u64::from(initramfs_bytes))
        .saturating_add(dtb.bytes)
        .saturating_add(kexec_mod_bytes);

    let info = UsbBundleInfo {
        present: true,
        can_install,
        has_initramfs: initramfs.is_some(),
        schema,
        kernel_bytes: kernel.bytes,
        initramfs_bytes,
        total_bytes: u32::try_from(total_u64).unwrap_or(u32::MAX),
        name: parse_bundle_name(&root),
        version: root
            .get_str("version")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
        board,
        sha256: kernel.sha256,
        bundle_dir: bundle_path.to_string_lossy().into_owned(),
    };
    Some(VerifiedUsbBundle {
        info,
        id: root
            .get_str("id")
            .or_else(|| root.get_str("os_id"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        rootfs_tar_sha256: root
            .get_str("rootfs_tar_sha256")
            .or_else(|| root.get("rootfs_tar").and_then(|v| v.get_str("sha256")))
            .or_else(|| root.get_str("rootfs_sha256"))
            .map(str::trim)
            .filter(|s| is_valid_sha256_hex(s))
            .map(str::to_ascii_lowercase),
        kernel_rel_path: kernel.rel_path,
        dtb_rel_path: dtb.rel_path,
        dtb_sha256: dtb.sha256,
        initramfs_rel_path: initramfs.as_ref().map(|a| a.rel_path.clone()),
        initramfs_sha256: initramfs.map(|a| a.sha256),
        initramfs_install_error: root
            .get_str("initramfs_install_error")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        cmdline: root
            .get_str("cmdline")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}
