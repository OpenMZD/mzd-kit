// SPDX-License-Identifier: GPL-3.0-or-later
//! `bt-addr` CLI subcommand (native Linux `AF_BLUETOOTH` MGMT BD_ADDR + radio config).

use super::{next_val, parse_on_off};
use mzd_carrier::bt_mgmt::{
    BdAddr, ControllerProbe, ControllerSettingsUpdate, DEFAULT_BT_TIMEOUT_MS, MAX_BT_TIMEOUT_MS,
    MGMT_SETTING_CONNECTABLE, MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED,
    apply_controller_settings, ensure_public_address, open_native_mgmt, wait_for_controller,
};

struct ParsedBtAddrArgs {
    index: u16,
    timeout_ms: u64,
    target_addr: Option<BdAddr>,
    settings: ControllerSettingsUpdate,
}

fn parse_bt_addr_args(args: &[String]) -> Result<ParsedBtAddrArgs, String> {
    let mut index: u16 = 0;
    let mut timeout_ms: u64 = DEFAULT_BT_TIMEOUT_MS;
    let mut info_only = false;
    let mut target_addr_raw: Option<String> = None;
    let mut settings = ControllerSettingsUpdate::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                let raw = next_val(args, &mut i, "--index")?;
                index = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --index `{raw}` (expected 0..65534)"))?;
                if index == u16::MAX {
                    return Err("invalid --index 65535 (reserved for HCI_DEV_NONE)".to_string());
                }
            }
            "--timeout-ms" => {
                let raw = next_val(args, &mut i, "--timeout-ms")?;
                timeout_ms = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout-ms `{raw}`"))?;
                if timeout_ms == 0 || timeout_ms > MAX_BT_TIMEOUT_MS {
                    return Err(format!(
                        "--timeout-ms must be in 1..={MAX_BT_TIMEOUT_MS} (got {timeout_ms})"
                    ));
                }
            }
            "--info" => info_only = true,
            "--set" | "--mac" => {
                if target_addr_raw.is_some() {
                    return Err("multiple BD_ADDR arguments specified".to_string());
                }
                let flag = args[i].as_str();
                target_addr_raw = Some(next_val(args, &mut i, flag)?);
            }
            "--power" => {
                let raw = next_val(args, &mut i, "--power")?;
                settings.power = Some(parse_on_off("--power", &raw)?);
            }
            "--connectable" => {
                let raw = next_val(args, &mut i, "--connectable")?;
                settings.connectable = Some(parse_on_off("--connectable", &raw)?);
            }
            "--fast-conn" => {
                let raw = next_val(args, &mut i, "--fast-conn")?;
                settings.fast_conn = Some(parse_on_off("--fast-conn", &raw)?);
            }
            arg if !arg.starts_with('-') => {
                if target_addr_raw.is_some() {
                    return Err(format!("unexpected extra positional argument `{arg}`"));
                }
                target_addr_raw = Some(arg.to_string());
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    if info_only && (target_addr_raw.is_some() || !settings.is_empty()) {
        return Err("`--info` cannot be combined with `--set` or radio setting flags".to_string());
    }

    let target_addr = match target_addr_raw {
        Some(ref raw) => Some(BdAddr::parse(raw).map_err(|e| e.to_string())?),
        None => None,
    };

    Ok(ParsedBtAddrArgs {
        index,
        timeout_ms,
        target_addr,
        settings,
    })
}

pub(crate) fn cmd_bt_addr(args: &[String]) -> i32 {
    let parsed = match parse_bt_addr_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("BT_ADDR_FAIL: {e}");
            return 1;
        }
    };

    let timeout = std::time::Duration::from_millis(parsed.timeout_ms);
    let mut transport = match open_native_mgmt() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("BT_ADDR_FAIL: {e}");
            return 1;
        }
    };

    let index = parsed.index;
    if let Some(addr) = parsed.target_addr {
        let outcome = match ensure_public_address(transport.as_mut(), index, addr, timeout) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("BT_ADDR_FAIL: {e}");
                return 1;
            }
        };
        if !parsed.settings.is_empty() {
            let final_settings = match apply_controller_settings(
                transport.as_mut(),
                index,
                parsed.settings,
                timeout,
            ) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("BT_ADDR_FAIL: {e}");
                    return 1;
                }
            };
            println!(
                "BT_ADDR_OK: index={index} addr={} changed={} powered={} connectable={} fast_conn={}",
                outcome.addr,
                usize::from(outcome.changed),
                usize::from((final_settings & MGMT_SETTING_POWERED) != 0),
                usize::from((final_settings & MGMT_SETTING_CONNECTABLE) != 0),
                usize::from((final_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0),
            );
        } else {
            println!(
                "BT_ADDR_OK: index={index} addr={} changed={}",
                outcome.addr,
                usize::from(outcome.changed)
            );
        }
        return 0;
    }

    if !parsed.settings.is_empty() {
        let final_settings =
            match apply_controller_settings(transport.as_mut(), index, parsed.settings, timeout) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("BT_ADDR_FAIL: {e}");
                    return 1;
                }
            };
        println!(
            "BT_MGMT_OK: index={index} powered={} connectable={} fast_conn={}",
            usize::from((final_settings & MGMT_SETTING_POWERED) != 0),
            usize::from((final_settings & MGMT_SETTING_CONNECTABLE) != 0),
            usize::from((final_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0),
        );
        return 0;
    }

    match wait_for_controller(transport.as_mut(), index, timeout) {
        Ok(ControllerProbe::Configured(info)) => {
            println!(
                "BT_ADDR_INFO: index={index} state=configured addr={} powered={} connectable={} fast_conn={} missing_opts=0x0",
                info.addr,
                usize::from(info.powered()),
                usize::from(info.connectable()),
                usize::from(info.fast_connectable()),
            );
            0
        }
        Ok(ControllerProbe::Unconfigured {
            missing_options, ..
        }) => {
            println!(
                "BT_ADDR_INFO: index={index} state=unconfigured addr=none powered=0 connectable=0 fast_conn=0 missing_opts=0x{missing_options:x}"
            );
            0
        }
        Ok(ControllerProbe::Absent) => {
            eprintln!("BT_ADDR_FAIL: hci{index} not present");
            1
        }
        Err(e) => {
            eprintln!("BT_ADDR_FAIL: {e}");
            1
        }
    }
}
