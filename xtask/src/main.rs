// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask`: single-source-of-truth doc generation (`docs [--check]`) and Docker-backed
//! ARMv7 OS/BSP artifact assembly (`build-*`).

#![forbid(unsafe_code)]

mod bsp;
mod evidence;
mod hygiene;
#[cfg(test)]
mod invariants_test;
mod markdown;
mod render_html;
mod render_md;
mod rust_sdk_doc;
#[cfg(test)]
mod tests;

use clap::{Args, Parser, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub(crate) const REPO_GITHUB_BASE: &str = "https://github.com/OpenMZD/mzd-kit";
pub(crate) const CONFORMANCE_SUITE_REL: &str =
    "sdk/crates/mzd-conformance/tests/contract_conformance.rs";

#[derive(Parser)]
#[command(
    name = "xtask",
    about = "mzd-kit documentation SSOT sync and Docker ARMv7 OS artifact builders"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct DocsArgs {
    /// Fail non-zero if any generated doc region drifted or hygiene failed
    #[arg(long)]
    check: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Regenerate or verify all marked doc tables, evidence, and Markdown links
    Docs(DocsArgs),
    /// Build stripped, ABI-verified ARMv7-A hard-float and static musl Layer-1 binaries
    BuildArmhfBins(bsp::armhf::BuildArmhfArgs),
    /// Build and verify reproducible U-Boot Stage 1 SPL (mzd-stage1.bin)
    BuildStage1(bsp::stage1::BuildStage1Args),
    /// Provision Debian 12 Bookworm armhf sysroot, BusyBox base initramfs, and public firmware
    BuildSysroot(bsp::sysroot::BuildSysrootArgs),
    /// Cross-compile lean Bookworm ARMv7 Mesa 24.0.9 etnaviv + kmsro GLES2 overlay
    BuildEtnaviv(bsp::etnaviv::BuildEtnavivArgs),
    /// Cross-compile slim ARMv7 dbus, bluez, hostapd, static-OpenSSL wpa_supplicant, and OpenSSH
    BuildSlimRadio(bsp::slim_radio::BuildSlimRadioArgs),
    /// Assemble Linux 7.3.7 zImage, DTB, RAM initramfs, Two-Stage payloads, and base tarball
    BuildBase(Box<bsp::base_image::BuildBaseArgs>),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let root = repo_root();
    match cli.cmd {
        Cmd::Docs(a) => run_docs(a.check),
        Cmd::BuildArmhfBins(a) => finish(bsp::armhf::run(&root, &a)),
        Cmd::BuildStage1(a) => finish(bsp::stage1::run(&root, &a)),
        Cmd::BuildSysroot(a) => finish(bsp::sysroot::run(&root, &a)),
        Cmd::BuildEtnaviv(a) => finish(bsp::etnaviv::run(&root, &a)),
        Cmd::BuildSlimRadio(a) => finish(bsp::slim_radio::run(&root, &a)),
        Cmd::BuildBase(a) => finish(bsp::base_image::run(&root, &a)),
    }
}

fn finish(res: Result<(), String>) -> ExitCode {
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask error: {e}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn repo_root() -> PathBuf {
    if let Ok(dir) = std::env::var("MZD_REPO_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("Cargo.toml").is_file() && cwd.join("xtask/Cargo.toml").is_file() {
            return cwd;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate must live directly under repository root")
        .to_path_buf()
}

fn run_docs(check_only: bool) -> ExitCode {
    let root = repo_root();
    if let Err(errs) = evidence::verify_all_evidence_and_links(&root) {
        for e in errs {
            eprintln!("xtask docs error: {e}");
        }
        return ExitCode::FAILURE;
    }

    let changed = match sync_generated_docs(&root, check_only) {
        Ok(changed) => changed,
        Err(errs) => {
            for e in errs {
                eprintln!("xtask docs error: {e}");
            }
            if check_only {
                eprintln!("hint: run `cargo xtask docs` to regenerate synced doc regions");
            }
            return ExitCode::FAILURE;
        }
    };

    if let Err(errs) = hygiene::verify_doc_hygiene(&root) {
        for e in errs {
            eprintln!("xtask docs hygiene error: {e}");
        }
        return ExitCode::FAILURE;
    }

    if check_only {
        println!(
            "xtask docs --check: OK (all evidence, links, anchors & hygiene lints verified; 0 drifted regions across 6 files)"
        );
    } else if changed.is_empty() {
        println!("xtask docs: already up to date (0 files modified)");
    } else {
        for rel in changed {
            println!("xtask docs: updated {rel}");
        }
    }
    ExitCode::SUCCESS
}

struct DocTarget {
    rel_path: &'static str,
    regions: Vec<(&'static str, String)>,
}

fn build_generated_doc_targets(root: &Path) -> Result<[DocTarget; 6], Vec<String>> {
    let sdk_protocol = rust_sdk_doc::render_rust_sdk_protocol_md(root).map_err(|e| vec![e])?;
    let sdk_display = rust_sdk_doc::render_rust_sdk_display_md(root).map_err(|e| vec![e])?;
    let sdk_dmabuf = rust_sdk_doc::render_rust_sdk_dmabuf_md(root).map_err(|e| vec![e])?;

    Ok([
        DocTarget {
            rel_path: "docs/CAPABILITIES.md",
            regions: vec![
                (
                    "capabilities-summary",
                    render_md::render_capabilities_summary_md(),
                ),
                (
                    "capabilities-catalog",
                    render_md::render_capabilities_catalog_md(),
                ),
                (
                    "capabilities-gaps",
                    render_md::render_capabilities_gaps_md(),
                ),
                (
                    "capabilities-evidence",
                    render_md::render_capabilities_evidence_md(),
                ),
            ],
        },
        DocTarget {
            rel_path: "docs/PROTOCOL_V1.md",
            regions: vec![
                (
                    "protocol-state-shm-fields",
                    render_md::render_protocol_state_shm_md(),
                ),
                (
                    "protocol-state-shm-flags",
                    render_md::render_protocol_state_flags_md(),
                ),
                (
                    "protocol-hal-events",
                    render_md::render_protocol_hal_events_md(),
                ),
                (
                    "protocol-hal-commands",
                    render_md::render_protocol_hal_commands_md(),
                ),
                (
                    "protocol-audio-eq",
                    render_md::render_protocol_audio_eq_md(),
                ),
                (
                    "protocol-vehicle-settings",
                    render_md::render_protocol_vehicle_settings_md(),
                ),
            ],
        },
        DocTarget {
            rel_path: "docs/VIP_SPI_MAP.md",
            regions: vec![(
                "vip-catalog-summary",
                render_md::render_vip_catalog_summary_md(),
            )],
        },
        DocTarget {
            rel_path: "docs/RUST_SDK.md",
            regions: vec![
                ("rust-sdk-mzd-protocol", sdk_protocol),
                ("rust-sdk-mzd-display", sdk_display),
                ("rust-sdk-mzd-dmabuf-egl", sdk_dmabuf),
            ],
        },
        DocTarget {
            rel_path: "docs/BUILD_AN_OS.md",
            regions: vec![
                (
                    "mzd-vm-script-dsl",
                    render_md::render_mzd_vm_script_dsl_md(),
                ),
                (
                    "mzd-guest-toml-schema",
                    render_md::render_mzd_guest_toml_schema_md(),
                ),
                (
                    "mzd-check-elf-rules",
                    render_md::render_mzd_check_elf_rules_md(),
                ),
            ],
        },
        DocTarget {
            rel_path: "docs/site/index.html",
            regions: vec![
                (
                    "site-capabilities",
                    render_html::render_site_capabilities_html(),
                ),
                (
                    "site-state-shm-fields",
                    render_html::render_site_state_shm_fields_html(),
                ),
                (
                    "site-state-shm-flags",
                    render_html::render_site_state_shm_flags_html(),
                ),
                (
                    "site-hal-events",
                    render_html::render_site_hal_events_html(),
                ),
                (
                    "site-hal-commands",
                    render_html::render_site_hal_commands_html(),
                ),
            ],
        },
    ])
}

fn sync_generated_docs(root: &Path, check_only: bool) -> Result<Vec<String>, Vec<String>> {
    let targets = build_generated_doc_targets(root)?;
    let mut errors = Vec::new();
    let mut changed = Vec::new();

    for DocTarget { rel_path, regions } in targets {
        let full = root.join(rel_path);
        let original = match fs::read_to_string(&full) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read {rel_path}: {e}"));
                continue;
            }
        };

        let mut updated = original.clone();
        let mut file_ok = true;
        for (region, replacement) in regions {
            match replace_marker_region(&updated, region, &replacement) {
                Ok(next) => updated = next,
                Err(msg) => {
                    errors.push(format!("{rel_path}: {msg}"));
                    file_ok = false;
                }
            }
        }
        if !file_ok {
            continue;
        }

        if updated != original {
            if check_only {
                errors.push(format!(
                    "generated docs drift detected in {rel_path} (run `cargo xtask docs`)"
                ));
            } else if let Err(e) = fs::write(&full, &updated) {
                errors.push(format!("failed to write {rel_path}: {e}"));
            } else {
                changed.push(rel_path.to_string());
            }
        }
    }

    if errors.is_empty() {
        Ok(changed)
    } else {
        Err(errors)
    }
}

fn replace_marker_region(doc: &str, region: &str, body: &str) -> Result<String, String> {
    let start_marker = format!("<!-- generated:{region}:start -->");
    let end_marker = format!("<!-- generated:{region}:end -->");

    let start_hits: Vec<usize> = doc.match_indices(&start_marker).map(|(i, _)| i).collect();
    let end_hits: Vec<usize> = doc.match_indices(&end_marker).map(|(i, _)| i).collect();

    if start_hits.is_empty() {
        return Err(format!("missing start marker `{start_marker}`"));
    }
    if start_hits.len() > 1 {
        return Err(format!("duplicate start marker `{start_marker}`"));
    }
    if end_hits.is_empty() {
        return Err(format!("missing end marker `{end_marker}`"));
    }
    if end_hits.len() > 1 {
        return Err(format!("duplicate end marker `{end_marker}`"));
    }

    let start_idx = start_hits[0];
    let end_idx = end_hits[0];
    let after_start = start_idx + start_marker.len();
    if end_idx < after_start {
        return Err(format!(
            "end marker `{end_marker}` precedes start marker `{start_marker}`"
        ));
    }

    let end_line_start = doc[..end_idx].rfind('\n').map_or(0, |nl| nl + 1);
    let end_indent = &doc[end_line_start..end_idx];
    let keep_indent = if end_indent.chars().all(|c| c == ' ' || c == '\t') {
        end_indent
    } else {
        ""
    };

    let trimmed = body.trim_end_matches('\n');
    let mut out = String::with_capacity(doc.len() + trimmed.len());
    out.push_str(&doc[..after_start]);
    out.push('\n');
    if !trimmed.is_empty() {
        out.push_str(trimmed);
        out.push('\n');
    }
    out.push_str(keep_indent);
    out.push_str(&doc[end_idx..]);
    Ok(out)
}
