// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & end-to-end integration tests for `mzd-carrier`.

#[path = "chainloader/common.rs"]
mod common;
#[path = "chainloader/engine_boot.rs"]
mod engine_boot;
#[path = "chainloader/kexec_stock.rs"]
mod kexec_stock;
#[path = "chainloader/manifest_verify.rs"]
mod manifest_verify;
#[path = "chainloader/platform_quiesce.rs"]
mod platform_quiesce;
#[path = "chainloader/stager_glk2.rs"]
mod stager_glk2;
