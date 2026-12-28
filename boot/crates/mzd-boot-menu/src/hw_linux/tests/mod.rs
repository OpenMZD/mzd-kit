// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd_boot_menu::hw_linux`.

mod sysfs_linux;
mod vip_lvds;

use super::*;
use std::path::{Path, PathBuf};

fn sample_usb_bundle(bundle_dir: &str, id: &str, name: &str, version: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        bundle_dir: PathBuf::from(bundle_dir),
        id: Some(id.to_string()),
        name: name.to_string(),
        version: Some(version.to_string()),
        kernel_path: PathBuf::from(format!("{bundle_dir}/boot/zImage")),
        kernel_sha256: "aa".repeat(32),
        dtb_path: PathBuf::from(format!("{bundle_dir}/boot/imx6q-mazda-cmu.dtb")),
        dtb_sha256: "bb".repeat(32),
        initramfs_path: None,
        initramfs_sha256: None,
        two_stage: None,
        rootfs_tar_sha256: None,
        cmdline: None,
        bundled_mzd_boot_sha256: None,
        bundled_mzd_boot_version: None,
        install_tips: Vec::new(),
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

#[test]
fn systemic_guard_zero_raw_umount2_outside_umount2_rcu_safe_in_stage2_crates() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_root = manifest_dir
        .parent()
        .expect("boot/crates parent of mzd-boot-menu");
    let targets = [
        crates_root.join("mzd-boot-menu/src"),
        crates_root.join("mzd-option-a2-ffx00/src"),
    ];
    let raw_needle = concat!("umount2", "(");
    let safe_needle = concat!("umount2_rcu_safe", "(");
    let decl_needle = concat!("fn umount2", "(target:");
    let call_needle = concat!("unsafe { umount2", "(cpath.as_ptr()");

    let mut rs_files = Vec::new();
    for dir in &targets {
        collect_rs_files(dir, &mut rs_files);
    }
    let mut raw_calls = Vec::new();
    for p in rs_files {
        let src =
            std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
        for (idx, line) in src.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let code = trimmed.split("//").next().unwrap_or("");
            if code.contains(raw_needle) && !code.contains(safe_needle) {
                raw_calls.push(format!("{}:{}: {}", p.display(), idx + 1, trimmed));
            }
        }
    }
    // Exactly two code lines permitted across BOTH Stage 2 crates:
    //   1. `fn umount2(...)` extern declaration strictly inside `umount2_rcu_safe()`
    //   2. `unsafe { umount2(cpath.as_ptr(), ...) }` strictly inside `umount2_rcu_safe()`
    assert_eq!(
        raw_calls.len(),
        2,
        "expected ONLY the single-source extern decl + call inside umount2_rcu_safe; found:\n{}",
        raw_calls.join("\n")
    );
    assert!(
        raw_calls
            .iter()
            .all(|hit| hit.contains("mzd-boot-menu/src/hw_linux/rcu_umount.rs")),
        "raw umount2 found outside hw_linux/rcu_umount.rs:\n{}",
        raw_calls.join("\n")
    );
    assert!(
        raw_calls.iter().any(|hit| hit.contains(decl_needle)),
        "missing local extern decl inside umount2_rcu_safe:\n{}",
        raw_calls.join("\n")
    );
    assert!(
        raw_calls.iter().any(|hit| hit.contains(call_needle)),
        "missing single-source syscall inside umount2_rcu_safe:\n{}",
        raw_calls.join("\n")
    );
}
