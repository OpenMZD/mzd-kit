// SPDX-License-Identifier: GPL-3.0-or-later
//! Sysfs Reverse GPIO (`DI_VIP_SHIFTR`, GPIO 43) parsing & polarity resolution (FMVSS 111).

use super::read_bounded_to_string;
use std::io;
use std::path::Path;

/// Parse a sysfs GPIO value file (`"0\n"` or `"1\n"`) with configured polarity.
pub fn parse_gpio_value(raw: &str, active_low: bool) -> Result<bool, String> {
    match raw.trim() {
        "0" => Ok(active_low),
        "1" => Ok(!active_low),
        other => Err(format!(
            "unexpected GPIO value {other:?} (expected '0' or '1')"
        )),
    }
}

/// Return `true` if the parent directory of `value_path` is a raw numeric sysfs GPIO
/// node (e.g. `/sys/class/gpio/gpio43/value`), whose hardware polarity is active-HIGH.
fn is_raw_numbered_gpio_node(value_path: &Path) -> bool {
    let Some(name) = value_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    name.strip_prefix("gpio")
        .map(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

/// Resolve the effective active-low polarity for a Mazda Gen-1 `DI_VIP_SHIFTR` (GPIO 43)
/// sysfs `value` path (FMVSS 111 fail-closed).
///
/// Raw `GPIO43` is active-HIGH (`0` = Park, `1` = Reverse):
/// - If `explicit_override` is `Some(flag)` (`--reverse-active-low` / `--reverse-active-high`),
///   returns `Ok(flag)` unconditionally.
/// - Otherwise inspects sibling `active_low`:
///   - `"1"` -> `Ok(true)` (stock 3.0.35 `/sys/class/gpio/Reverse`: `0` = Reverse, `1` = Park)
///   - `"0"` -> `Ok(false)` (raw `/sys/class/gpio/gpio43`: `1` = Reverse, `0` = Park)
///   - `NotFound` -> `Ok(false)` if parent dir is raw `gpio<digits>` (active-HIGH!), else `Ok(default_active_low)`
///   - Any other I/O error or unexpected content -> `Err(...)` (fail-closed -> exit 13!)
pub fn resolve_gpio_active_low(
    value_path: &Path,
    default_active_low: bool,
    explicit_override: Option<bool>,
) -> Result<bool, String> {
    if let Some(flag) = explicit_override {
        return Ok(flag);
    }
    let Some(parent) = value_path.parent() else {
        return Ok(default_active_low);
    };
    let active_low_path = parent.join("active_low");
    match read_bounded_to_string(&active_low_path, 16) {
        Ok(raw) => match raw.trim() {
            "1" => Ok(true),
            "0" => Ok(false),
            other => Err(format!(
                "corrupt sysfs {} value {other:?} (expected '0' or '1')",
                active_low_path.display()
            )),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if is_raw_numbered_gpio_node(value_path) {
                Ok(false)
            } else {
                Ok(default_active_low)
            }
        }
        Err(e) => Err(format!("failed reading {}: {e}", active_low_path.display())),
    }
}
