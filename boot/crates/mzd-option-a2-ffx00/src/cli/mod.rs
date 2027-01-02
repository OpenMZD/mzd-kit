// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI subcommand implementations for `option-a2-ffx00`.

mod ffx_cmds;

pub(crate) use ffx_cmds::{cmd_inspect, cmd_revert};

pub(super) fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}
