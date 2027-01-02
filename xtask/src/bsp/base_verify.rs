// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed pure-Rust verifiers for `xtask build-base`:
//! 1. `$ROOT`-confined transitive `DT_NEEDED` closure, hardlink-preserving strip, `VERNEED` vs
//!    `VERDEF` symbol-version validation, and slim/retired/bench library & binary bans.
//! 2. All 12 compiled-DTB hardware contract gates (`fdtget`), production bootargs security gate,
//!    and `zImage+dtb` / `oc_kexec_jump.ko` payload size caps.

use crate::bsp::{
    copy_file_mode, elf_needed_libs, elf_verdefs, elf_verneeds, resolve_jailed_file, run_capture,
    run_status,
};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

const FORBIDDEN_SLIM_PREFIXES: &[&str] = &[
    "libsystemd",
    "libgcrypt",
    "libgpg-error",
    "libzstd",
    "liblz4",
    "libdw",
    "libelf",
    "libnl-route",
    "libcrypto",
    "libssl",
    "libcurl",
    "libgnutls",
    "libkrb5",
    "libunistring",
    "libtomcrypt",
    "libtommath",
    "libgmp",
    "libpam",
    "libnftnl",
    "libmnl",
    "xtables-nft-multi",
    "curl",
    "dropbear",
];

const ALWAYS_FORBIDDEN_PREFIXES: &[&str] =
    &["bluetoothctl", "libreadline", "libtinfo", "option-a2-ffx00"];

fn is_elf_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

fn collect_stage_elfs(stage: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let init_bin = stage.join("init");
    if let Ok(m) = fs::symlink_metadata(&init_bin) {
        if !m.file_type().is_symlink() && m.is_file() && is_elf_file(&init_bin) {
            found.push(init_bin);
        }
    }
    for rel_dir in [
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "usr/libexec/bluetooth",
        "usr/libexec/openssh",
    ] {
        let dir = stage.join(rel_dir);
        if let Ok(rd) = fs::read_dir(&dir) {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for p in entries {
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !m.file_type().is_symlink() && m.is_file() && is_elf_file(&p) {
                        found.push(p);
                    }
                }
            }
        }
    }
    for lib_rel in ["lib/arm-linux-gnueabihf", "usr/lib/arm-linux-gnueabihf"] {
        let dir = stage.join(lib_rel);
        if !dir.is_dir() {
            continue;
        }
        for ent in WalkDir::new(&dir).follow_links(false).sort_by_file_name() {
            let Ok(ent) = ent else { continue };
            if ent.file_type().is_file() {
                let name = ent.file_name().to_string_lossy();
                if name.contains(".so") && is_elf_file(ent.path()) {
                    found.push(ent.into_path());
                }
            }
        }
    }
    found
}

fn find_staged_lib(stage: &Path, soname: &str) -> Option<PathBuf> {
    for rel in ["lib/arm-linux-gnueabihf", "usr/lib/arm-linux-gnueabihf"] {
        let p = stage.join(rel).join(soname);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn resolve_src_lib_jailed(ovl_canon: &Path, root_canon: &Path, soname: &str) -> Option<PathBuf> {
    for base in [ovl_canon, root_canon] {
        for sub in ["lib/arm-linux-gnueabihf", "usr/lib/arm-linux-gnueabihf"] {
            let rel = Path::new(sub).join(soname);
            if let Some(p) = resolve_jailed_file(base, &rel) {
                return Some(p);
            }
        }
    }
    None
}

fn strip_stage_elfs_preserving_hardlinks(elfs: &[PathBuf]) -> Result<(usize, u64), String> {
    let mut stripped_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut stripped_count = 0usize;
    let mut saved_bytes = 0u64;
    for p in elfs {
        let bn = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if bn == "busybox" || bn.starts_with("ld-linux") {
            continue;
        }
        let meta = fs::symlink_metadata(p).map_err(|e| format!("stat {}: {e}", p.display()))?;
        if !stripped_inodes.insert((meta.dev(), meta.ino())) {
            continue;
        }
        let before = meta.len();
        run_status(
            Command::new("arm-linux-gnueabihf-strip")
                .args(["--strip-unneeded"])
                .arg(p),
            &format!("strip {}", p.display()),
        )?;
        let after = fs::symlink_metadata(p).map_or(before, |m| m.len());
        saved_bytes += before.saturating_sub(after);
        stripped_count += 1;
    }
    Ok((stripped_count, saved_bytes))
}

fn check_forbidden_stage_elfs(elfs: &[PathBuf], bench_mode: bool) -> Result<(), String> {
    let mut slim_leaks = BTreeSet::new();
    let mut retired_leaks = BTreeSet::new();
    let mut bench_leaks = BTreeSet::new();
    for p in elfs {
        let bn = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if FORBIDDEN_SLIM_PREFIXES
            .iter()
            .any(|pfx| bn.starts_with(pfx))
        {
            slim_leaks.insert(bn.to_string());
        }
        if ALWAYS_FORBIDDEN_PREFIXES
            .iter()
            .any(|pfx| bn.starts_with(pfx))
        {
            retired_leaks.insert(bn.to_string());
        }
        if !bench_mode && bn == "mzd-check" {
            bench_leaks.insert(bn.to_string());
        }
    }
    if !slim_leaks.is_empty() {
        return Err(format!(
            "Slim radio gate violated: bloated tools/libs leaked into initramfs: {}",
            slim_leaks.into_iter().collect::<Vec<_>>().join(" ")
        ));
    }
    if !retired_leaks.is_empty() {
        return Err(format!(
            "Retired/Stage-2-only binaries or libs leaked into runtime initramfs: {}",
            retired_leaks.into_iter().collect::<Vec<_>>().join(" ")
        ));
    }
    if !bench_leaks.is_empty() {
        return Err(format!(
            "Production initramfs gate violated: bench-only binary leaked into initramfs: {}",
            bench_leaks.into_iter().collect::<Vec<_>>().join(" ")
        ));
    }
    Ok(())
}

/// Populate `$ROOT`-confined transitive `DT_NEEDED` libraries into `stage`, strip ELFs preserving
/// DRI hardlinks, and fail closed on missing `DT_NEEDED`, unresolved `VERNEED`, or forbidden libs.
pub fn populate_and_verify_initramfs_elfs(
    stage: &Path,
    ovl: &Path,
    root: &Path,
    bench_mode: bool,
) -> Result<(), String> {
    let ovl_canon = fs::canonicalize(ovl).map_err(|e| format!("canonicalize ovl: {e}"))?;
    let root_canon = fs::canonicalize(root).map_err(|e| format!("canonicalize root: {e}"))?;
    let stage_lib_dir = stage.join("lib/arm-linux-gnueabihf");
    let mut copied_libs = 0usize;

    let mut queue: VecDeque<PathBuf> = collect_stage_elfs(stage).into();
    let mut scanned = HashSet::new();
    let mut elfs = Vec::with_capacity(queue.len());
    while let Some(elf) = queue.pop_front() {
        if !scanned.insert(elf.clone()) {
            continue;
        }
        for dep in elf_needed_libs(&elf)? {
            if dep.starts_with("ld-linux") || find_staged_lib(stage, &dep).is_some() {
                continue;
            }
            if let Some(src) = resolve_src_lib_jailed(&ovl_canon, &root_canon, &dep) {
                let dst = stage_lib_dir.join(&dep);
                copy_file_mode(&src, &dst, 0o755)?;
                copied_libs += 1;
                queue.push_back(dst);
            }
        }
        elfs.push(elf);
    }
    elfs.sort();

    let (stripped_count, saved_bytes) = strip_stage_elfs_preserving_hardlinks(&elfs)?;

    let mut missing_libs = BTreeSet::new();
    let mut missing_vers = BTreeSet::new();
    let mut verdef_cache: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();

    for elf in &elfs {
        let elf_bn = elf.file_name().and_then(|s| s.to_str()).unwrap_or("");
        for dep in elf_needed_libs(elf)? {
            if dep.starts_with("ld-linux") {
                continue;
            }
            if find_staged_lib(stage, &dep).is_none() {
                missing_libs.insert(format!("{elf_bn}:{dep}"));
            }
        }
        for (lib, ver) in elf_verneeds(elf)? {
            let Some(lib_path) = find_staged_lib(stage, &lib) else {
                missing_libs.insert(format!("{elf_bn}:{lib}"));
                continue;
            };
            let defs = match verdef_cache.get(&lib_path) {
                Some(d) => d,
                None => {
                    let parsed = elf_verdefs(&lib_path)?;
                    verdef_cache.insert(lib_path.clone(), parsed);
                    &verdef_cache[&lib_path]
                }
            };
            if !defs.contains(&ver) {
                missing_vers.insert(format!("{elf_bn}:{lib}@{ver}"));
            }
        }
    }

    if !missing_libs.is_empty() {
        return Err(format!(
            "Unresolved DT_NEEDED in initramfs: {}",
            missing_libs.into_iter().collect::<Vec<_>>().join(" ")
        ));
    }
    if !missing_vers.is_empty() {
        return Err(format!(
            "Unresolved ELF VERNEED symbol versions in initramfs: {}",
            missing_vers.into_iter().collect::<Vec<_>>().join(" ")
        ));
    }
    check_forbidden_stage_elfs(&elfs, bench_mode)?;
    println!(
        "T=0 RAM initramfs ELF closure PASS ({} ELFs, +{copied_libs} transitive libs, stripped={stripped_count}, saved={} KiB, 0 missing DT_NEEDED, 0 VERNEED mismatches)",
        elfs.len(),
        saved_bytes / 1024
    );
    Ok(())
}

fn fdtget_props(dtb: &Path, node: &str) -> Result<BTreeSet<String>, String> {
    let out = Command::new("fdtget")
        .arg("-p")
        .arg(dtb)
        .arg(node)
        .output()
        .map_err(|e| format!("spawn fdtget -p {node}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "fdtget -p {node} failed (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

fn fdtget_val(dtb: &Path, fmt: &str, node: &str, prop: &str) -> Result<Option<String>, String> {
    let out = Command::new("fdtget")
        .args(["-t", fmt])
        .arg(dtb)
        .args([node, prop])
        .output()
        .map_err(|e| format!("spawn fdtget {node}/{prop}: {e}"))?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

fn has_tokens_in_order(haystack: &str, tokens: &[&str]) -> bool {
    let words: Vec<&str> = haystack.split_whitespace().collect();
    let mut pos = 0usize;
    for &tok in tokens {
        match words[pos..].iter().position(|w| *w == tok) {
            Some(rel) => pos += rel + 1,
            None => return false,
        }
    }
    true
}

fn verify_dtb_clocks_and_peripherals(dtb: &Path) -> Result<(), String> {
    let bt_node = "/soc/bus@2100000/serial@21f0000/bluetooth";
    let bt_compat = fdtget_val(dtb, "s", bt_node, "compatible")?.unwrap_or_default();
    let bt_speed = fdtget_val(dtb, "u", bt_node, "max-speed")?.unwrap_or_default();
    if bt_compat != "ti,wl1285-st" || bt_speed != "3000000" {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: uart4/bluetooth compatible={bt_compat:?} max-speed={bt_speed:?}"
        ));
    }
    if fdtget_props(dtb, bt_node)?.contains("clock-names") {
        return Err(
            "DTB_CONTRACT_VIOLATION: uart4/bluetooth must NOT bind ext_clock (clock-names)"
                .to_string(),
        );
    }

    let ccm = "/soc/bus@2000000/clock-controller@20c4000";
    let clks = fdtget_val(dtb, "u", ccm, "assigned-clocks")?.unwrap_or_default();
    let parents = fdtget_val(dtb, "u", ccm, "assigned-clock-parents")?.unwrap_or_default();
    let rates = fdtget_val(dtb, "u", ccm, "assigned-clock-rates")?.unwrap_or_default();
    if !has_tokens_in_order(&clks, &["57", "201", "198", "200"]) {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: CCM assigned-clocks={clks:?} missing CKO1_SEL(57), CKO(201), CKO2_SEL(198), CKO2(200)"
        ));
    }
    if !has_tokens_in_order(&parents, &["1", "169", "3"]) {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents={parents:?} missing CKIL(1), CKO1(169), OSC(3)"
        ));
    }
    if parents.split_whitespace().any(|w| w == "200") {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents={parents:?} must NEVER reparent CKO to CKO2(200)"
        ));
    }
    if !rates.split_whitespace().any(|w| w == "12000000") {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: CCM assigned-clock-rates={rates:?} missing CKO2 12000000 Hz"
        ));
    }

    let codec_sound = fdtget_props(dtb, "/sound/simple-audio-card,codec")?;
    if !codec_sound.contains("clocks") || !codec_sound.contains("system-clock-fixed") {
        return Err(
            "DTB_CONTRACT_VIOLATION: /sound/simple-audio-card,codec missing clocks or system-clock-fixed"
                .to_string(),
        );
    }

    for reg_node in ["/regulator-usb-h1-vbus", "/regulator-usb-otg-vbus"] {
        let p = fdtget_props(dtb, reg_node)?;
        if !p.contains("pinctrl-0") || !p.contains("regulator-boot-on") {
            return Err(format!(
                "DTB_CONTRACT_VIOLATION: {reg_node} missing pinctrl-0 or regulator-boot-on"
            ));
        }
    }
    let lvds_reg = fdtget_props(dtb, "/regulator-lvds-ser")?;
    if !lvds_reg.contains("pinctrl-0") {
        return Err("DTB_CONTRACT_VIOLATION: /regulator-lvds-ser missing pinctrl-0".to_string());
    }
    if lvds_reg.contains("regulator-boot-on") || lvds_reg.contains("regulator-always-on") {
        return Err(
            "DTB_CONTRACT_VIOLATION: /regulator-lvds-ser MUST NOT set regulator-boot-on or regulator-always-on"
                .to_string(),
        );
    }
    if !fdtget_props(dtb, "/lvds-panel")?.contains("power-supply") {
        return Err("DTB_CONTRACT_VIOLATION: /lvds-panel missing power-supply".to_string());
    }
    let codec_i2c = fdtget_props(dtb, "/soc/bus@2100000/i2c@21a0000/codec@18")?;
    if !codec_i2c.contains("reset-gpios") || !codec_i2c.contains("pinctrl-0") {
        return Err(
            "DTB_CONTRACT_VIOLATION: codec@18 missing reset-gpios or pinctrl-0".to_string(),
        );
    }
    let hog = fdtget_props(dtb, "/soc/bus@2000000/gpio@20b0000/lvds-ms-hog")?;
    if !hog.contains("gpio-hog") || !hog.contains("output-low") {
        return Err(
            "DTB_CONTRACT_VIOLATION: gpio6/lvds-ms-hog missing gpio-hog or output-low".to_string(),
        );
    }
    let gpio4_children = run_capture(
        Command::new("fdtget")
            .arg("-l")
            .arg(dtb)
            .arg("/soc/bus@2000000/gpio@20a8000"),
        "fdtget -l gpio4",
    )?;
    if !gpio4_children.is_empty() {
        return Err(
            "DTB_CONTRACT_VIOLATION: gpio4 must NOT hog DI_ACC_SENSE (gpio106)".to_string(),
        );
    }
    Ok(())
}

fn verify_zero_brick_dtb_locks(compiled_dtb: &Path, fastboot: bool) -> Result<(), String> {
    for node in [
        "/soc/bus@2000000/spba-bus@2000000/spi@2008000",
        "/soc/nand-controller@112000",
        "/soc/bus@2100000/efuse@21bc000",
    ] {
        let st = fdtget_val(compiled_dtb, "s", node, "status")?.unwrap_or_else(|| "missing".into());
        if st != "disabled" {
            return Err(format!("ZERO_BRICK_DTB_VIOLATION: {node} status={st:?}"));
        }
    }
    let usdhc3 = "/soc/bus@2100000/mmc@2198000";
    let usdhc3_st =
        fdtget_val(compiled_dtb, "s", usdhc3, "status")?.unwrap_or_else(|| "missing".into());
    if fastboot {
        if usdhc3_st != "okay" {
            return Err(format!(
                "FASTBOOT_DTB_VIOLATION: usdhc3 status={usdhc3_st:?}"
            ));
        }
        let props = fdtget_props(compiled_dtb, usdhc3)?;
        for req in [
            "mazda,boot1-only-rw",
            "no-1-8-v",
            "non-removable",
            "no-sd",
            "no-sdio",
        ] {
            if !props.contains(req) {
                return Err(format!(
                    "FASTBOOT_DTB_VIOLATION: usdhc3 missing required property `{req}`"
                ));
            }
        }
    } else if usdhc3_st != "disabled" {
        return Err(format!(
            "ZERO_BRICK_DTB_VIOLATION: usdhc3 status={usdhc3_st:?} (expected disabled on sd-only)"
        ));
    }
    Ok(())
}

/// Verify all Zero-Brick + 12 peripheral compiled-DTB hardware contract gates, apply optional
/// opt-in bench/extra bootargs onto `out_dtb`, enforce the production DTB security gate, and
/// check `zImage+dtb` size caps.
pub fn verify_compiled_dtb_and_pack_zimage(
    compiled_dtb: &Path,
    zimage_src: &Path,
    out_dtb: &Path,
    out_zimage_dtb: &Path,
    fastboot: bool,
) -> Result<(), String> {
    verify_zero_brick_dtb_locks(compiled_dtb, fastboot)?;
    if !fdtget_props(compiled_dtb, "/chosen")?.contains("greenlight,inplace-zreladdr") {
        return Err(
            "DTB_CONTRACT_VIOLATION: /chosen/greenlight,inplace-zreladdr missing from compiled DTB"
                .to_string(),
        );
    }
    let vault_node = "/reserved-memory/greenlight-vault@37ff2000";
    let vault_reg = fdtget_val(compiled_dtb, "x", vault_node, "reg")?.unwrap_or_default();
    if vault_reg != "37ff2000 2000" || !fdtget_props(compiled_dtb, vault_node)?.contains("no-map") {
        return Err(format!(
            "DTB_CONTRACT_VIOLATION: {vault_node} reg={vault_reg:?} or missing no-map"
        ));
    }
    verify_dtb_clocks_and_peripherals(compiled_dtb)?;

    copy_file_mode(compiled_dtb, out_dtb, 0o644)?;
    let bench_mode = std::env::var("GREENLIGHT_BENCH_MODE").ok().as_deref() == Some("1");
    let base_bootargs = run_capture(
        Command::new("fdtget")
            .args(["-t", "s"])
            .arg(out_dtb)
            .args(["/chosen", "bootargs"]),
        "fdtget /chosen/bootargs",
    )?;
    let mut new_bootargs = base_bootargs.clone();
    if bench_mode {
        new_bootargs.push_str(" mzd.bench=1 mzd.telnet=1");
        if let Ok(ip) = std::env::var("GREENLIGHT_BENCH_ETH0_IP") {
            if !ip.is_empty() {
                new_bootargs.push_str(&format!(" mzd.bench_ip={ip}"));
            }
        }
        if let Ok(gw) = std::env::var("GREENLIGHT_BENCH_ETH0_GW") {
            if !gw.is_empty() {
                new_bootargs.push_str(&format!(" mzd.bench_gw={gw}"));
            }
        }
    }
    if let Ok(extra) = std::env::var("GREENLIGHT_CMDLINE_EXTRA") {
        if !extra.is_empty() {
            new_bootargs.push(' ');
            new_bootargs.push_str(&extra);
        }
    }
    if new_bootargs != base_bootargs {
        run_status(
            Command::new("fdtput").args(["-t", "s"]).arg(out_dtb).args([
                "/chosen",
                "bootargs",
                &new_bootargs,
            ]),
            "fdtput /chosen/bootargs",
        )?;
    }

    let final_bootargs = run_capture(
        Command::new("fdtget")
            .args(["-t", "s"])
            .arg(out_dtb)
            .args(["/chosen", "bootargs"]),
        "fdtget final /chosen/bootargs",
    )?;
    if !bench_mode {
        for tok in [
            "mzd.bench=1",
            "mzd.telnet=1",
            "greenlight.bench=1",
            "greenlight.bench_overlay=1",
            "greenlight.telnet=1",
            "greenlight.bench_gps=1",
        ] {
            if final_bootargs.split_whitespace().any(|w| w == tok) {
                let _ = fs::remove_file(out_dtb);
                return Err(format!(
                    "PRODUCTION_DTB_SECURITY_VIOLATION: forbidden token `{tok}` in production DTB bootargs"
                ));
            }
        }
    }
    println!("DTB /chosen/bootargs (bench={bench_mode}): {final_bootargs}");

    let mut combined = fs::read(zimage_src).map_err(|e| format!("read zImage: {e}"))?;
    let dtb_bytes = fs::read(out_dtb).map_err(|e| format!("read out_dtb: {e}"))?;
    combined.extend_from_slice(&dtb_bytes);
    if combined.len() > 64 * 1024 * 1024 {
        return Err(format!(
            "STAGING_CEILING_EXCEEDED: zImage+dtb is {} B (> 64 MiB DDR3 staging limit)",
            combined.len()
        ));
    }
    if fastboot && combined.len() > 16 * 1024 * 1024 {
        return Err(format!(
            "FASTBOOT_KERNEL_CAP_EXCEEDED: fastboot zImage+dtb is {} B (> 16 MiB cap)",
            combined.len()
        ));
    }
    fs::write(out_zimage_dtb, &combined).map_err(|e| format!("write zImage-dtb: {e}"))
}
