// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI subcommand modules and shared argument parsing helpers for `mzd-carrier`.

pub(crate) mod boot;
pub(crate) mod kexec_stock;
mod kexec_stock_args;
pub(crate) mod pack;
pub(crate) mod vault_bt;

pub(crate) fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

pub(crate) fn parse_u64_hex_or_dec(raw: &str) -> Result<u64, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|_| format!("invalid hex value `{raw}`"))
    } else {
        raw.parse::<u64>()
            .map_err(|_| format!("invalid integer value `{raw}`"))
    }
}

pub(crate) fn parse_u32_hex_or_dec(raw: &str, flag: &str) -> Result<u32, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex value `{raw}` for `{flag}`"))
    } else {
        raw.parse::<u32>()
            .map_err(|_| format!("invalid integer value `{raw}` for `{flag}`"))
    }
}

pub(crate) fn parse_on_off(flag: &str, raw: &str) -> Result<bool, String> {
    match raw {
        "on" | "1" | "true" => Ok(true),
        "off" | "0" | "false" => Ok(false),
        other => Err(format!(
            "invalid value `{other}` for `{flag}` (expected on|off)"
        )),
    }
}
