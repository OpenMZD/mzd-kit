// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured HomeKit / Wireless CarPlay pairing key registry & CSPRNG WPA2-PSK helpers.

use crate::integrity::{ZeroizingBytes, zeroize_string};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Schema version for `carplay_pairings.glp`.
pub const CARPLAY_PAIRINGS_SCHEMA_V1: u32 = 1;

/// Maximum paired iOS CarPlay/HomeKit controllers stored in `CarPlayPairingRegistry`.
pub const MAX_PAIRED_CONTROLLERS: usize = 32;

/// WPA2-PSK legal ASCII passphrase bounds (IEEE 802.11i).
pub const WPA2_PSK_MIN_LEN: usize = 8;
pub const WPA2_PSK_MAX_LEN: usize = 63;

/// Validate a WPA2-PSK passphrase (`8..=63` printable non-whitespace ASCII, zero control/newline chars
/// so `hostapd.conf` line injection is impossible).
pub fn validate_wpa2_passphrase(psk: &str) -> Result<(), String> {
    if !(WPA2_PSK_MIN_LEN..=WPA2_PSK_MAX_LEN).contains(&psk.len()) {
        return Err(format!(
            "wifi_wpa2_passphrase must be {WPA2_PSK_MIN_LEN}..={WPA2_PSK_MAX_LEN} ASCII bytes"
        ));
    }
    if !psk.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(
            "wifi_wpa2_passphrase must contain only printable non-whitespace ASCII characters"
                .to_string(),
        );
    }
    Ok(())
}

/// Generate a cryptographically random per-car CarPlay Wi-Fi WPA2-PSK passphrase from OS CSPRNG
/// (`getrandom(2)` on Linux with `/dev/urandom` fallback) using rejection sampling over an
/// unambiguous 57-character alphanumeric alphabet (20 chars ~= 116.7 bits of entropy; zero bias,
/// zero hardcoded fallback, RAII-zeroized buffer on all return/error paths).
pub fn generate_wpa2_passphrase() -> Result<String, String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    const TARGET_LEN: usize = 20;
    // Largest multiple of ALPHABET.len() (57) <= 256 is 228 (4 * 57) for unbiased rejection sampling.
    const LIMIT: u8 = ((256usize / ALPHABET.len()) * ALPHABET.len()) as u8;

    let mut out = String::with_capacity(TARGET_LEN);
    let mut buf = ZeroizingBytes::from_vec(vec![0u8; 64]);
    while out.len() < TARGET_LEN {
        fill_csprng_bytes(&mut buf)?;
        for &b in buf.iter() {
            if b < LIMIT {
                out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
                if out.len() == TARGET_LEN {
                    break;
                }
            }
        }
    }
    validate_wpa2_passphrase(&out)?;
    Ok(out)
}

fn fill_csprng_bytes(dst: &mut [u8]) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let mut filled = 0usize;
        let mut use_urandom = false;
        while filled < dst.len() {
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_getrandom,
                    dst[filled..].as_mut_ptr(),
                    dst.len() - filled,
                    0u32,
                )
            };
            if rc > 0 {
                filled += rc as usize;
                continue;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ENOSYS) => {
                    use_urandom = true;
                    break;
                }
                _ => return Err(format!("getrandom(2) failed for Wi-Fi PSK: {err}")),
            }
        }
        if !use_urandom {
            return Ok(());
        }
    }

    use std::fs::File;
    use std::io::Read;
    let mut urandom = File::open("/dev/urandom")
        .map_err(|e| format!("failed to open /dev/urandom for Wi-Fi PSK: {e}"))?;
    urandom
        .read_exact(dst)
        .map_err(|e| format!("failed reading /dev/urandom for Wi-Fi PSK: {e}"))
}

/// A paired iOS CarPlay / HomeKit controller record (HAP Ed25519 long-term public key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedController {
    /// HAP controller identifier (UUID or UTF-8 ID).
    pub controller_id: String,
    /// Controller Ed25519 long-term public key (64 hex chars = 32 bytes).
    pub ltpk_hex: String,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub bt_mac: Option<String>,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub paired_epoch_s: u64,
    #[serde(default)]
    pub last_seen_epoch_s: u64,
}

/// Structured CarPlay / HomeKit identity and controller pairing key registry (`0600` on disk).
///
/// Implements redacted [`fmt::Debug`] (never logs `accessory_ltsk_hex`) and zeroes out the
/// long-term secret key buffer on [`Drop`].
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarPlayPairingRegistry {
    /// Accessory HAP pairing ID (e.g. `"AA:BB:CC:DD:EE:FF"`).
    #[serde(default)]
    pub accessory_id: Option<String>,
    /// Accessory Ed25519 long-term secret key (64 hex chars = 32 bytes).
    #[serde(default)]
    pub accessory_ltsk_hex: Option<String>,
    /// Accessory Ed25519 long-term public key (64 hex chars = 32 bytes).
    #[serde(default)]
    pub accessory_ltpk_hex: Option<String>,
    /// Per-car CSPRNG-generated CarPlay Wi-Fi AP WPA2-PSK passphrase (redacted in `Debug`,
    /// zeroized on `Drop`; replaces hardcoded `greenlight2026`).
    #[serde(default)]
    pub wifi_wpa2_passphrase: Option<String>,
    /// Paired iOS controllers sorted by `controller_id`.
    #[serde(default)]
    pub controllers: Vec<PairedController>,
}

impl fmt::Debug for CarPlayPairingRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarPlayPairingRegistry")
            .field("accessory_id", &self.accessory_id)
            .field(
                "accessory_ltsk_hex",
                &self.accessory_ltsk_hex.as_ref().map(|_| "<redacted>"),
            )
            .field("accessory_ltpk_hex", &self.accessory_ltpk_hex)
            .field(
                "wifi_wpa2_passphrase",
                &self.wifi_wpa2_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("controllers", &self.controllers)
            .finish()
    }
}

impl Drop for CarPlayPairingRegistry {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.accessory_ltsk_hex {
            zeroize_string(secret);
        }
        if let Some(ref mut psk) = self.wifi_wpa2_passphrase {
            zeroize_string(psk);
        }
    }
}

impl CarPlayPairingRegistry {
    /// Validate hex key lengths, WPA2 passphrase safety, controller count, non-empty IDs,
    /// and uniqueness of `controller_id`.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref k) = self.accessory_ltsk_hex {
            validate_hex_key("accessory_ltsk_hex", k, 64)?;
        }
        if let Some(ref k) = self.accessory_ltpk_hex {
            validate_hex_key("accessory_ltpk_hex", k, 64)?;
        }
        if let Some(ref psk) = self.wifi_wpa2_passphrase {
            validate_wpa2_passphrase(psk)?;
        }
        if self.controllers.len() > MAX_PAIRED_CONTROLLERS {
            return Err(format!(
                "paired controllers count {} exceeds cap {MAX_PAIRED_CONTROLLERS}",
                self.controllers.len()
            ));
        }
        let mut seen_ids = BTreeSet::new();
        for c in &self.controllers {
            if c.controller_id.trim().is_empty() {
                return Err("paired controller_id must not be empty".to_string());
            }
            if !seen_ids.insert(c.controller_id.as_str()) {
                return Err(format!(
                    "duplicate paired controller_id {:?}",
                    c.controller_id
                ));
            }
            validate_hex_key("controller.ltpk_hex", &c.ltpk_hex, 64)?;
        }
        Ok(())
    }

    /// Normalize hex key casing to lowercase and sort controllers deterministically.
    pub fn normalize(&mut self) {
        if let Some(ref mut k) = self.accessory_ltsk_hex {
            k.make_ascii_lowercase();
        }
        if let Some(ref mut k) = self.accessory_ltpk_hex {
            k.make_ascii_lowercase();
        }
        for c in &mut self.controllers {
            c.ltpk_hex.make_ascii_lowercase();
        }
        self.controllers
            .sort_by(|a, b| a.controller_id.cmp(&b.controller_id));
    }

    pub fn upsert_controller(&mut self, mut ctrl: PairedController) -> Result<(), String> {
        if ctrl.controller_id.trim().is_empty() {
            return Err("controller_id must not be empty".to_string());
        }
        ctrl.ltpk_hex.make_ascii_lowercase();
        validate_hex_key("controller.ltpk_hex", &ctrl.ltpk_hex, 64)?;
        if let Some(existing) = self
            .controllers
            .iter_mut()
            .find(|c| c.controller_id == ctrl.controller_id)
        {
            *existing = ctrl;
        } else {
            if self.controllers.len() >= MAX_PAIRED_CONTROLLERS {
                return Err(format!(
                    "paired controllers limit ({MAX_PAIRED_CONTROLLERS}) reached"
                ));
            }
            self.controllers.push(ctrl);
            self.controllers
                .sort_by(|a, b| a.controller_id.cmp(&b.controller_id));
        }
        Ok(())
    }

    pub fn remove_controller(&mut self, controller_id: &str) -> bool {
        let before = self.controllers.len();
        self.controllers
            .retain(|c| c.controller_id != controller_id);
        self.controllers.len() != before
    }

    pub fn find_controller(&self, controller_id: &str) -> Option<&PairedController> {
        self.controllers
            .iter()
            .find(|c| c.controller_id == controller_id)
    }
}

fn validate_hex_key(field: &str, s: &str, expected_len: usize) -> Result<(), String> {
    if s.len() != expected_len || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "{field} must be exactly {expected_len} hex characters"
        ));
    }
    Ok(())
}
