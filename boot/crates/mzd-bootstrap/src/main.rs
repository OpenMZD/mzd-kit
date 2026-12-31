// SPDX-License-Identifier: GPL-3.0-or-later
//! Static ARMv7 musl Stock Mazda Connect Gen-1 USB bootstrapper (`mzd-bootstrap`).
//!
//! Strictly zero-Stock-rootfs-mutation flow invoked via a 6-line `tweaks.sh` trampoline:
//! serves the native Stock Opera `Dialog3Ctrl` prompt over `127.0.0.1` (`tiny_http`) to
//! either Try Live once from USB or launch the Direct Stage 2 Two-Stage installer.

mod prompt;
mod sys;
mod usb_entry;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mzd-bootstrap",
    about = "Stock Mazda Connect Gen-1 zero-mutation USB bootstrapper, OEM prompt server, and FAT32 USB stager"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// USB entry point invoked by the minimal tweaks.sh trampoline.
    UsbEntry(usb_entry::UsbEntryArgs),
    /// Native Stock Mazda Opera Dialog3Ctrl 3-button USB prompt controller.
    OemPrompt(prompt::OemPromptArgs),
    /// Build a ready-to-copy FAT32 USB bootstrapper folder and/or deterministic .zip archive.
    StageUsb(usb_entry::StageUsbArgs),
}

/// Custom exit-code wrapper so FMVSS 111 Reverse (13) and carrier codes propagate cleanly.
#[derive(Debug)]
pub(crate) struct ExitError {
    pub code: u8,
    pub message: String,
}

impl std::fmt::Display for ExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExitError {}

pub(crate) fn exit_err(code: u8, msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ExitError {
        code,
        message: msg.into(),
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if let Some(ex) = err.downcast_ref::<ExitError>() {
                if !ex.message.is_empty() {
                    eprintln!("ERROR: {}", ex.message);
                }
                return ExitCode::from(ex.code);
            }
            eprintln!("ERROR: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    match Cli::parse().command {
        Command::UsbEntry(args) => usb_entry::run_usb_entry(&args),
        Command::OemPrompt(args) => prompt::run(&args),
        Command::StageUsb(args) => usb_entry::run_stage_usb(&args),
    }
}

pub(crate) fn resolve_root_path(root: &std::path::Path, rel: &str) -> PathBuf {
    root.join(rel.trim_start_matches('/'))
}
