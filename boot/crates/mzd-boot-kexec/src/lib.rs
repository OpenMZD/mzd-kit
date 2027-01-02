// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot-kexec`: Read-only hardware preflight, pure-Rust SHA-256 + `.mzd` OS bundle
//! (`manifest.toml` schema v2) verification, FDT `/chosen` patching, Stock `"TOOB"` extraction,
//! and ARMv7 Linux `SYS_kexec_load` orchestration for Live-USB Try Once and Stock escape.

pub use mzd_boot_layout::{cpio, sha256, toob as toob_table};

pub mod fdt;
pub mod kexec;
pub mod manifest;
pub mod p4_ota;
pub mod proc_mounts;
pub mod toob;
pub mod vip;
pub mod zimage;
