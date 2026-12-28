// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI subcommand implementations for `option-a2-ffx00`.

mod ffx_cmds;
mod stage2_cmds;
mod stock_ops;
mod uninstall;

pub(crate) use ffx_cmds::{
    cmd_backup_stock, cmd_inspect, cmd_install_stage1, cmd_preflight, cmd_revert,
};
pub(crate) use stage2_cmds::{cmd_flash_helper_exec, cmd_stage2_menu};
pub(crate) use uninstall::cmd_path_a_uninstall;

pub(super) fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}
