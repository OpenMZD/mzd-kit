// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-stage1`: reproducible U-Boot Stage 1 SPL builder & Zero-Brick verifier.

use crate::bsp::{
    chown_from_env, ensure_container_xtask, ensure_kernel_builder_image, ensure_safe_out_dir,
    host_uid_gid, nproc_str, run_status, sha256_file,
};
use clap::Args;
use goblin::elf::Elf;
use mzd_boot_layout::mzd1::MZD1_CAPS_DEFAULT;
use mzd_pack::{pack_stage1_bin, verify_stage1_bin, Stage1PackOptions};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Args)]
pub struct BuildStage1Args {
    /// Output directory (default: build/stage1-uboot)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Pre-downloaded u-boot tarball path (downloads & verifies SHA-256 if omitted)
    #[arg(long)]
    pub tarball: Option<PathBuf>,
    /// Docker builder image (default: content-hashed mzd-kernel-builder:<sha12>)
    #[arg(long)]
    pub docker_image: Option<String>,
    /// Optional Bookworm Rust builder image used to compile container xtask binary
    #[arg(long)]
    pub rust_image: Option<String>,
    /// Build directly on current Linux host without Docker
    #[arg(long)]
    pub native: bool,
    /// Execute directly inside the Linux kernel-builder container
    #[arg(long)]
    pub in_container: bool,
    /// Run dual-address QEMU sabrelite PIC smoke tests
    #[arg(long)]
    pub qemu_smoke: bool,
}

struct Stage1Env {
    uboot_version: String,
    tarball_name: String,
    tarball_url: String,
    tarball_sha256: String,
    semver: String,
    abi: u16,
    max_bytes: usize,
}

const FORBIDDEN_CONFIGS: &[&str] = &[
    "CONFIG_EXT4_WRITE",
    "CONFIG_MMC_HW_PARTITIONING",
    "CONFIG_MMC_IO_VOLTAGE",
    "CONFIG_MMC_UHS_SUPPORT",
    "CONFIG_MMC_HS200_SUPPORT",
    "CONFIG_MMC_HS400_SUPPORT",
    "CONFIG_SPI",
    "CONFIG_DM_SPI",
    "CONFIG_SPI_FLASH",
    "CONFIG_MTD",
    "CONFIG_NAND",
    "CONFIG_MXC_OCOTP",
    "CONFIG_FSL_CAAM",
    "CONFIG_USB",
    "CONFIG_VIDEO",
    "CONFIG_PINCTRL",
    "CONFIG_CMDLINE",
    "CONFIG_NET",
    "CONFIG_EFI_LOADER",
];

const REQUIRED_CONFIGS: &[&str] = &[
    "CONFIG_TARGET_MAZDA_CMU_STAGE1",
    "CONFIG_POSITION_INDEPENDENT",
    "CONFIG_SILENT_CONSOLE",
    "CONFIG_NO_NET",
    "CONFIG_FS_EXT4",
    "CONFIG_MMC_WRITE",
    "CONFIG_SYS_FSL_ESDHC_HAS_DDR_MODE",
];

const FORBIDDEN_SYM_PREFIXES: &[&str] = &[
    "gpmi",
    "nand",
    "spi_flash",
    "mtd",
    "ocotp",
    "fuse",
    "ext4fs_write",
    "usb",
    "eth",
    "fec",
    "arp",
    "mmc_erase",
    "mmc_hwpart",
    "mmc_boot_wp",
];

fn load_stage1_env(repo: &Path) -> Result<Stage1Env, String> {
    let path = repo.join("boot/stage1/uboot-version.env");
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut map = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
        }
    }
    let get = |k: &str| {
        map.get(k)
            .cloned()
            .ok_or_else(|| format!("missing `{k}` in {}", path.display()))
    };
    Ok(Stage1Env {
        uboot_version: get("UBOOT_VERSION")?,
        tarball_name: get("UBOOT_TARBALL_NAME")?,
        tarball_url: get("UBOOT_TARBALL_URL")?,
        tarball_sha256: get("UBOOT_TARBALL_SHA256")?,
        semver: get("STAGE1_SEMVER")?,
        abi: get("STAGE1_ABI_VERSION")?
            .parse::<u16>()
            .map_err(|e| format!("invalid STAGE1_ABI_VERSION: {e}"))?,
        max_bytes: get("STAGE1_MAX_BYTES")?
            .parse::<usize>()
            .map_err(|e| format!("invalid STAGE1_MAX_BYTES: {e}"))?,
    })
}

fn has_forbidden_sym_token(sym: &str) -> bool {
    let lower = sym.to_ascii_lowercase();
    for &tok in FORBIDDEN_SYM_PREFIXES {
        if lower.starts_with(tok) || lower.contains(&format!("_{tok}")) {
            return true;
        }
    }
    false
}

fn audit_uboot_config_and_elf(src_dir: &Path) -> Result<(), String> {
    let cfg = fs::read_to_string(src_dir.join(".config"))
        .map_err(|e| format!("read u-boot .config: {e}"))?;
    for &off in FORBIDDEN_CONFIGS {
        let needle = format!("{off}=y");
        if cfg.lines().any(|l| l.trim() == needle) {
            return Err(format!("Zero-Brick lock violated: {needle}"));
        }
    }
    for &on in REQUIRED_CONFIGS {
        let needle = format!("{on}=y");
        if !cfg.lines().any(|l| l.trim() == needle) {
            return Err(format!("required Stage 1 option missing: {needle}"));
        }
    }

    let elf_bytes =
        fs::read(src_dir.join("u-boot")).map_err(|e| format!("read u-boot ELF: {e}"))?;
    let elf = Elf::parse(&elf_bytes).map_err(|e| format!("parse u-boot ELF: {e}"))?;
    let mut saw_mzb1 = false;
    let mut saw_bwrite = false;
    for sym in elf.syms.iter() {
        let Some(name) = elf.strtab.get_at(sym.st_name) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if has_forbidden_sym_token(name) {
            return Err(format!("forbidden symbol `{name}` present in Stage 1 ELF"));
        }
        if name == "mzb1_write_sector" {
            saw_mzb1 = true;
        } else if name == "mmc_bwrite" {
            saw_bwrite = true;
        }
    }
    if !saw_mzb1 || !saw_bwrite {
        return Err(format!(
            "Stage 1 ELF missing required symbols (mzb1_write_sector={saw_mzb1}, mmc_bwrite={saw_bwrite})"
        ));
    }

    let check_reloc = |r_type: u32| -> Result<(), String> {
        if r_type != 0 && r_type != goblin::elf::reloc::R_ARM_RELATIVE {
            return Err(format!(
                "non-PIC ARM relocation type {r_type} found in Stage 1 u-boot ELF"
            ));
        }
        Ok(())
    };
    for r in elf.dynrels.iter().chain(elf.dynrelas.iter()) {
        check_reloc(r.r_type)?;
    }
    for (_, relocs) in &elf.shdr_relocs {
        for r in relocs.iter() {
            check_reloc(r.r_type)?;
        }
    }
    Ok(())
}

fn prepare_uboot_source(
    stage1_dir: &Path,
    tarball: &Path,
    work_dir: &Path,
    uboot_ver: &str,
) -> Result<PathBuf, String> {
    run_status(
        Command::new("tar")
            .args(["-xf"])
            .arg(tarball)
            .arg("-C")
            .arg(work_dir),
        "extract u-boot tarball",
    )?;
    let src = work_dir.join(format!("u-boot-{uboot_ver}"));
    let board_dst = src.join("board/mazda/cmu_gen1");
    fs::create_dir_all(&board_dst).map_err(|e| format!("mkdir board_dst: {e}"))?;
    for f in ["Kconfig", "Makefile", "mzb1.h", "cmu_gen1.c"] {
        fs::copy(
            stage1_dir.join("board/mazda/cmu_gen1").join(f),
            board_dst.join(f),
        )
        .map_err(|e| format!("copy board/{f}: {e}"))?;
    }
    fs::copy(
        stage1_dir.join("include/configs/mazda_cmu_stage1.h"),
        src.join("include/configs/mazda_cmu_stage1.h"),
    )
    .map_err(|e| format!("copy mazda_cmu_stage1.h: {e}"))?;
    fs::copy(
        stage1_dir.join("configs/mazda_cmu_stage1_defconfig"),
        src.join("configs/mazda_cmu_stage1_defconfig"),
    )
    .map_err(|e| format!("copy defconfig: {e}"))?;
    fs::copy(
        stage1_dir.join("dts/imx6q-mazda-cmu-stage1.dts"),
        src.join("arch/arm/dts/imx6q-mazda-cmu-stage1.dts"),
    )
    .map_err(|e| format!("copy stage1 dts: {e}"))?;

    let mut patches: Vec<PathBuf> = fs::read_dir(stage1_dir.join("patches"))
        .map_err(|e| format!("read stage1 patches: {e}"))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("patch"))
        .collect();
    patches.sort();
    for p in patches {
        let f = File::open(&p).map_err(|e| format!("open {}: {e}", p.display()))?;
        run_status(
            Command::new("patch")
                .arg("-d")
                .arg(&src)
                .args(["-p1", "--fuzz=0", "--batch"])
                .stdin(Stdio::from(f)),
            &format!("patch {}", p.display()),
        )?;
    }
    Ok(src)
}

fn compile_stage1_inner(
    stage1_dir: &Path,
    tarball: &Path,
    out_dir: &Path,
    uboot_ver: &str,
    epoch: u64,
) -> Result<(), String> {
    let work_dir = std::env::temp_dir().join(format!("mzd-stage1-build-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir work_dir: {e}"))?;

    let res = (|| -> Result<(), String> {
        let src = prepare_uboot_source(stage1_dir, tarball, &work_dir, uboot_ver)?;

        let make_base = |target: &str, jobs: Option<&str>| {
            let mut cmd = Command::new("make");
            cmd.arg("-C").arg(&src);
            if let Some(j) = jobs {
                cmd.arg(format!("-j{j}"));
            }
            cmd.args(["ARCH=arm", "CROSS_COMPILE=arm-linux-gnueabihf-", target])
                .env("KBUILD_BUILD_USER", "mzd-kit")
                .env("KBUILD_BUILD_HOST", "reproducible")
                .env("KBUILD_BUILD_TIMESTAMP", "2025-01-01 00:00:00 +0000")
                .env("LC_ALL", "C")
                .env("TZ", "UTC")
                .env("SOURCE_DATE_EPOCH", epoch.to_string());
            cmd
        };
        run_status(
            &mut make_base("mazda_cmu_stage1_defconfig", None),
            "u-boot defconfig",
        )?;
        let jobs = nproc_str(None);
        run_status(&mut make_base("u-boot.bin", Some(&jobs)), "u-boot build")?;
        audit_uboot_config_and_elf(&src)?;

        let test_bin = work_dir.join("mzb1_v2_test");
        run_status(
            Command::new("gcc")
                .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-I"])
                .arg(stage1_dir.join("board/mazda/cmu_gen1"))
                .arg(stage1_dir.join("tests/mzb1_v2_test.c"))
                .arg("-o")
                .arg(&test_bin),
            "compile mzb1_v2_test",
        )?;
        run_status(&mut Command::new(&test_bin), "run mzb1_v2_test")?;

        let stub_obj = work_dir.join("stage1_stub.o");
        run_status(
            Command::new("arm-linux-gnueabihf-gcc")
                .args([
                    "-mcpu=cortex-a9",
                    "-marm",
                    "-mfloat-abi=soft",
                    "-nostdlib",
                    "-c",
                ])
                .arg(stage1_dir.join("stage1_stub.S"))
                .arg("-o")
                .arg(&stub_obj),
            "assemble stage1_stub.S",
        )?;
        run_status(
            Command::new("arm-linux-gnueabihf-objcopy")
                .args(["-O", "binary"])
                .arg(&stub_obj)
                .arg(out_dir.join("stage1_stub.bin")),
            "objcopy stage1_stub.bin",
        )?;
        fs::copy(src.join("u-boot.bin"), out_dir.join("u-boot.bin"))
            .map_err(|e| format!("copy u-boot.bin: {e}"))?;
        fs::copy(src.join("dts/dt.dtb"), out_dir.join("dt.dtb"))
            .map_err(|e| format!("copy dt.dtb: {e}"))?;
        chown_from_env(&[
            &out_dir.join("stage1_stub.bin"),
            &out_dir.join("u-boot.bin"),
            &out_dir.join("dt.dtb"),
        ]);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work_dir);
    res
}

fn run_qemu_pic_smoke(final_bin: &Path) -> Result<(), String> {
    for addr in ["0x10008000", "0x12000000"] {
        let out = Command::new("timeout")
            .args([
                "6",
                "qemu-system-arm",
                "-M",
                "sabrelite",
                "-m",
                "1024",
                "-nographic",
                "-monitor",
                "none",
                "-serial",
                "null",
                "-serial",
                "stdio",
                "-device",
                &format!(
                    "loader,file={},addr={addr},force-raw=on,cpu-num=0",
                    final_bin.display()
                ),
            ])
            .output()
            .map_err(|e| format!("qemu-system-arm: {e}"))?;
        let log = String::from_utf8_lossy(&out.stdout);
        if !log.contains("[MZD1]")
            || !log.contains(&format!("pc={addr}"))
            || !log.contains("[MZD1_BENCH_DONE]")
        {
            return Err(format!("QEMU sabrelite PIC smoke failed at {addr}:\n{log}"));
        }
    }
    Ok(())
}

fn ensure_verified_uboot_tarball(
    env: &Stage1Env,
    override_path: Option<&Path>,
) -> Result<PathBuf, String> {
    let tarball = match override_path {
        Some(p) => fs::canonicalize(p).map_err(|e| format!("tarball {}: {e}", p.display()))?,
        None => {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            let cache_dir = PathBuf::from(home).join(".cache/mzd-kit/stage1");
            fs::create_dir_all(&cache_dir).map_err(|e| format!("mkdir cache: {e}"))?;
            let dest = cache_dir.join(&env.tarball_name);
            crate::bsp::fetch_verified_tarball(&dest, &env.tarball_sha256, &[&env.tarball_url])?;
            dest
        }
    };
    let actual_sha = sha256_file(&tarball)?;
    if actual_sha != env.tarball_sha256 {
        return Err(format!(
            "U-Boot tarball SHA-256 mismatch: expected {}, got {actual_sha}",
            env.tarball_sha256
        ));
    }
    Ok(tarball)
}

pub fn run(repo: &Path, args: &BuildStage1Args) -> Result<(), String> {
    let env = load_stage1_env(repo)?;
    let epoch: u64 = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_735_689_600);

    if args.in_container {
        let out_dir = args.out.clone().unwrap_or_else(|| PathBuf::from("/out"));
        let tarball = args
            .tarball
            .as_deref()
            .ok_or_else(|| "--tarball required with --in-container".to_string())?;
        return compile_stage1_inner(
            &repo.join("boot/stage1"),
            tarball,
            &out_dir,
            &env.uboot_version,
            epoch,
        );
    }

    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/stage1-uboot"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", !args.native)?;
    let tarball = ensure_verified_uboot_tarball(&env, args.tarball.as_deref())?;

    if args.native {
        compile_stage1_inner(
            &repo.join("boot/stage1"),
            &tarball,
            &out_canon,
            &env.uboot_version,
            epoch,
        )?;
    } else {
        let (uid, gid) = host_uid_gid();
        let xtask_bin = ensure_container_xtask(repo, args.rust_image.as_deref(), false)?;
        let docker_image = ensure_kernel_builder_image(repo, args.docker_image.as_deref())?;
        run_status(
            Command::new("docker")
                .args(["run", "--rm"])
                .args(["-e", &format!("SOURCE_DATE_EPOCH={epoch}")])
                .args(["-e", "MZD_REPO_DIR=/repo"])
                .args(["-e", &format!("HOST_UID={uid}")])
                .args(["-e", &format!("HOST_GID={gid}")])
                .args(["-v", &format!("{}:/repo:ro", repo.display())])
                .args([
                    "-v",
                    &format!("{}:/usr/local/bin/xtask:ro", xtask_bin.display()),
                ])
                .args([
                    "-v",
                    &format!("{}:/tarball/{}:ro", tarball.display(), env.tarball_name),
                ])
                .args(["-v", &format!("{}:/out", out_canon.display())])
                .arg(&docker_image)
                .args([
                    "/usr/local/bin/xtask",
                    "build-stage1",
                    "--in-container",
                    "--tarball",
                    &format!("/tarball/{}", env.tarball_name),
                    "--out",
                    "/out",
                ]),
            "stage1 docker build",
        )?;
    }

    let stub = out_canon.join("stage1_stub.bin");
    let uboot = out_canon.join("u-boot.bin");
    let dtb = out_canon.join("dt.dtb");
    let dtb_bytes = fs::metadata(&dtb).map_or(0, |m| m.len());
    let final_bin = out_canon.join("mzd-stage1.bin");

    pack_stage1_bin(&Stage1PackOptions {
        stub_path: &stub,
        uboot_path: &uboot,
        out_path: &final_bin,
        semver: &env.semver,
        abi_ver: env.abi,
        caps: MZD1_CAPS_DEFAULT,
        max_bytes: env.max_bytes,
        epoch_s: epoch,
    })
    .map_err(|e| format!("pack_stage1_bin: {e}"))?;
    let verified = verify_stage1_bin(&final_bin, env.max_bytes)
        .map_err(|e| format!("verify_stage1_bin: {e}"))?;

    let _ = fs::remove_file(&stub);
    let _ = fs::remove_file(&uboot);
    let _ = fs::remove_file(&dtb);

    fs::write(
        out_canon.join("mzd-stage1.bin.sha256"),
        format!("{}  mzd-stage1.bin\n", verified.sha256),
    )
    .map_err(|e| format!("write sha256: {e}"))?;
    let receipt = format!(
        "uboot_version={}\nuboot_tarball_sha256={}\nstage1_semver={}\nstage1_abi={}\nstage1_bytes={}\nstage1_max_bytes={}\nstage1_dtb_bytes={}\nstage1_sha256={}\nsource_date_epoch={}\nzero_brick_gate=PASS\npic_reloc_gate=PASS\n",
        env.uboot_version,
        env.tarball_sha256,
        env.semver,
        env.abi,
        verified.total_bytes,
        env.max_bytes,
        dtb_bytes,
        verified.sha256,
        epoch,
    );
    fs::write(out_canon.join("mzd-stage1.build-receipt.txt"), receipt)
        .map_err(|e| format!("write build receipt: {e}"))?;

    if args.qemu_smoke {
        run_qemu_pic_smoke(&final_bin)?;
    }

    println!(
        "STAGE1_BUILD_OK: {} ({} B / {} B, sha256={})",
        final_bin.display(),
        verified.total_bytes,
        env.max_bytes,
        verified.sha256
    );
    Ok(())
}
