// SPDX-License-Identifier: GPL-3.0-or-later
//! Real hardware Zero-Brick, host C/C++ unit test, docs-site, and zero-host-script invariants
//! executed automatically by standard `cargo test --workspace`.

use crate::repo_root;
use std::fs;
use std::process::Command;
use walkdir::WalkDir;

#[test]
fn dts_and_kconfig_enforce_zero_brick_hardware_locks() {
    let root = repo_root();
    let sd_dts = fs::read_to_string(root.join("bsp/mazda-gen1/imx6q-mazda-cmu.dts")).unwrap();
    let fb_dts =
        fs::read_to_string(root.join("bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts")).unwrap();
    let kfrag = fs::read_to_string(root.join("bsp/mazda-gen1/kernel.fragment")).unwrap();

    // Production DTS files must never enable bench/telnet flags or write-enable SPI-NOR / OCOTP.
    for (name, dts) in [("sd-only", &sd_dts), ("fastboot", &fb_dts)] {
        for bad in [
            "greenlight.bench=1",
            "greenlight.telnet=1",
            "mzd.bench=1",
            "mzd.telnet=1",
        ] {
            assert!(
                !dts.contains(bad),
                "{name} DTS must not contain bench/telnet token `{bad}`"
            );
        }
    }
    assert!(
        sd_dts.contains("&ecspi1") && sd_dts.contains("&gpmi") && sd_dts.contains("&ocotp"),
        "sd-only DTS must explicitly disable ecspi1, gpmi, and ocotp"
    );
    assert!(
        fb_dts.contains("mazda,boot1-only-rw") && fb_dts.contains("no-1-8-v"),
        "fastboot DTS must enforce mazda,boot1-only-rw and no-1-8-v on usdhc3"
    );
    for must_disable in ["CONFIG_MTD is not set", "CONFIG_NVMEM_IMX_OCOTP is not set"] {
        assert!(
            kfrag.contains(must_disable),
            "kernel.fragment missing Zero-Brick lock `{must_disable}`"
        );
    }
    let patch_count = fs::read_dir(root.join("bsp/mazda-gen1/patches"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("patch"))
        .count();
    assert!(
        patch_count >= 25,
        "expected >= 25 kernel patches, found {patch_count}"
    );
}

#[test]
fn repo_has_zero_host_shell_or_python_scripts() {
    let root = repo_root();
    const ALLOWED_SH_PREFIXES: &[&str] = &[
        "bsp/mazda-gen1/init/",
        "bsp/mazda-gen1/layers/cprxd/",
        "scripts/tests/offline_init/",
        "boot/usb-bootstrapper/",
    ];
    let mut violations = Vec::new();
    for ent in WalkDir::new(&root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            name != ".git" && name != "target" && name != "build" && name != "dist"
        })
        .filter_map(Result::ok)
    {
        if !ent.file_type().is_file() {
            continue;
        }
        let rel = ent
            .path()
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with(".py") {
            violations.push(format!("forbidden Python file: {rel}"));
        } else if rel.ends_with(".sh") && !ALLOWED_SH_PREFIXES.iter().any(|p| rel.starts_with(p)) {
            violations.push(format!("forbidden host shell script: {rel}"));
        }
    }
    assert!(
        violations.is_empty(),
        "host .sh/.py files found outside target allowlist:\n{}",
        violations.join("\n")
    );
}

#[test]
fn stage1_mzb1_v2_c11_host_test_passes() {
    let root = repo_root();
    let cc = if Command::new("cc").arg("--version").output().is_ok() {
        "cc"
    } else if Command::new("gcc").arg("--version").output().is_ok() {
        "gcc"
    } else {
        return;
    };
    let bin = std::env::temp_dir().join(format!("mzd-mzb1-v2-test-{}", std::process::id()));
    let status = Command::new(cc)
        .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(root.join("boot/stage1/board/mazda/cmu_gen1"))
        .arg(root.join("boot/stage1/tests/mzb1_v2_test.c"))
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap();
    assert!(status.success(), "mzb1_v2_test.c compile failed");
    let run = Command::new(&bin).status().unwrap();
    let _ = fs::remove_file(&bin);
    assert!(run.success(), "mzb1_v2_test execution failed");
}

#[test]
fn docs_site_relative_assets_exist() {
    let root = repo_root();
    let site_dir = root.join("docs/site");
    let html = fs::read_to_string(site_dir.join("index.html")).unwrap();
    assert!(html.contains("<!DOCTYPE html>") || html.contains("<!doctype html>"));
    for attr in ["href=\"", "src=\""] {
        let mut rest = html.as_str();
        while let Some(pos) = rest.find(attr) {
            rest = &rest[pos + attr.len()..];
            let Some(end) = rest.find('"') else {
                break;
            };
            let target = &rest[..end];
            rest = &rest[end + 1..];
            if target.is_empty()
                || target.starts_with('#')
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("data:")
                || target.starts_with("mailto:")
            {
                continue;
            }
            let file_part = target.split(['#', '?']).next().unwrap_or("");
            if !file_part.is_empty() {
                assert!(
                    site_dir.join(file_part).exists(),
                    "docs/site/index.html references missing asset `{target}`"
                );
            }
        }
    }
}
