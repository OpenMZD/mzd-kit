// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-stage1`: reproducible U-Boot Stage 1 SPL builder & Zero-Brick verifier.

use crate::bsp::{ensure_safe_out_dir, host_uid_gid, run_status, sha256_file};
use clap::Args;
use mzd_boot_layout::mzd1::MZD1_CAPS_DEFAULT;
use mzd_pack::{pack_stage1_bin, verify_stage1_bin};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Args)]
pub struct BuildStage1Args {
    /// Output directory (default: build/stage1-uboot)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Pre-downloaded u-boot tarball path (downloads & verifies SHA-256 if omitted)
    #[arg(long)]
    pub tarball: Option<PathBuf>,
    /// Docker builder image
    #[arg(long, default_value = "mzd-kernel-builder:release")]
    pub docker_image: String,
    /// Build directly on current Linux host without Docker
    #[arg(long)]
    pub native: bool,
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

const STAGE1_BUILD_SH: &str = r#"
set -euo pipefail
export KBUILD_BUILD_USER="mzd-kit"
export KBUILD_BUILD_HOST="reproducible"
export KBUILD_BUILD_TIMESTAMP="2025-01-01 00:00:00 +0000"
export LC_ALL=C TZ=UTC

WORK_DIR="$(mktemp -d /tmp/mzd-stage1-build.XXXXXX)"
trap 'rm -rf "$WORK_DIR"' EXIT
tar -xzf "$TARBALL_IN" -C "$WORK_DIR"
SRC="$WORK_DIR/u-boot-${UBOOT_VERSION}"

mkdir -p "$SRC/board/mazda/cmu_gen1"
cp "$STAGE1_DIR/board/mazda/cmu_gen1/"{Kconfig,Makefile,mzb1.h,cmu_gen1.c} "$SRC/board/mazda/cmu_gen1/"
cp "$STAGE1_DIR/include/configs/mazda_cmu_stage1.h" "$SRC/include/configs/"
cp "$STAGE1_DIR/configs/mazda_cmu_stage1_defconfig" "$SRC/configs/"
cp "$STAGE1_DIR/dts/imx6q-mazda-cmu-stage1.dts" "$SRC/arch/arm/dts/"

for p in "$STAGE1_DIR"/patches/*.patch; do
  patch -d "$SRC" -p1 --fuzz=0 --batch < "$p"
done

make -C "$SRC" ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- mazda_cmu_stage1_defconfig
make -C "$SRC" -j"$(nproc 2>/dev/null || echo 4)" ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- u-boot.bin

CFG="$SRC/.config"
for off in CONFIG_EXT4_WRITE CONFIG_MMC_HW_PARTITIONING CONFIG_MMC_IO_VOLTAGE CONFIG_MMC_UHS_SUPPORT \
           CONFIG_MMC_HS200_SUPPORT CONFIG_MMC_HS400_SUPPORT CONFIG_SPI CONFIG_DM_SPI CONFIG_SPI_FLASH \
           CONFIG_MTD CONFIG_NAND CONFIG_MXC_OCOTP CONFIG_FSL_CAAM CONFIG_USB CONFIG_VIDEO CONFIG_PINCTRL \
           CONFIG_CMDLINE CONFIG_NET CONFIG_EFI_LOADER; do
  if grep -Eq "^${off}=y$" "$CFG"; then
    echo "ERROR: Zero-Brick lock violated: ${off}=y" >&2
    exit 1
  fi
done
for on in CONFIG_TARGET_MAZDA_CMU_STAGE1 CONFIG_POSITION_INDEPENDENT CONFIG_SILENT_CONSOLE \
          CONFIG_NO_NET CONFIG_FS_EXT4 CONFIG_MMC_WRITE CONFIG_SYS_FSL_ESDHC_HAS_DDR_MODE; do
  if ! grep -Eq "^${on}=y$" "$CFG"; then
    echo "ERROR: required Stage 1 option missing: ${on}=y" >&2
    exit 1
  fi
done

NM_OUT="$WORK_DIR/uboot.nm"
SYM_RE='(^|_)(gpmi|nand|spi_flash|mtd|ocotp|fuse|ext4fs_write|usb|eth|fec|arp|mmc_erase|mmc_hwpart|mmc_boot_wp)'
arm-linux-gnueabihf-nm "$SRC/u-boot" > "$NM_OUT"
if awk '{print $3}' "$NM_OUT" | grep -Eqi "$SYM_RE"; then
  echo "ERROR: forbidden symbols present in Stage 1 ELF" >&2
  exit 1
fi
grep -q ' mzb1_write_sector$' "$NM_OUT"
grep -q ' mmc_bwrite$' "$NM_OUT"

gcc -std=c11 -Wall -Wextra -Werror -I"$STAGE1_DIR/board/mazda/cmu_gen1" \
  "$STAGE1_DIR/tests/mzb1_v2_test.c" -o "$WORK_DIR/mzb1_v2_test"
"$WORK_DIR/mzb1_v2_test"

BAD_RELOCS="$(arm-linux-gnueabihf-readelf -r "$SRC/u-boot" | awk '/R_ARM_/ && !/R_ARM_RELATIVE/ {print}')"
if [ -n "$BAD_RELOCS" ]; then
  echo "ERROR: non-PIC relocations found in u-boot ELF" >&2
  exit 1
fi

arm-linux-gnueabihf-gcc -mcpu=cortex-a9 -marm -mfloat-abi=soft -nostdlib \
  -c "$STAGE1_DIR/stage1_stub.S" -o "$WORK_DIR/stage1_stub.o"
arm-linux-gnueabihf-objcopy -O binary "$WORK_DIR/stage1_stub.o" "$OUT_DIR/stage1_stub.bin"
cp -f "$SRC/u-boot.bin" "$OUT_DIR/u-boot.bin"
cp -f "$SRC/dts/dt.dtb" "$OUT_DIR/dt.dtb"
if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
  chown -R "${HOST_UID}:${HOST_GID}" "$OUT_DIR/stage1_stub.bin" "$OUT_DIR/u-boot.bin" "$OUT_DIR/dt.dtb" 2>/dev/null || true
fi
"#;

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
            if !dest.is_file() {
                let tmp = dest.with_extension("tmp");
                run_status(
                    Command::new("curl")
                        .args(["-fLsS", "--proto", "=https", "--retry", "3", "-o"])
                        .arg(&tmp)
                        .arg(&env.tarball_url),
                    "curl u-boot tarball",
                )?;
                fs::rename(&tmp, &dest).map_err(|e| format!("rename tarball: {e}"))?;
            }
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
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/stage1-uboot"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", !args.native)?;
    let tarball = ensure_verified_uboot_tarball(&env, args.tarball.as_deref())?;

    let epoch: u64 = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_735_689_600);
    let (uid, gid) = host_uid_gid();

    if args.native {
        run_status(
            Command::new("bash")
                .args(["-c", STAGE1_BUILD_SH])
                .env("SOURCE_DATE_EPOCH", epoch.to_string())
                .env("UBOOT_VERSION", &env.uboot_version)
                .env("STAGE1_DIR", repo.join("boot/stage1"))
                .env("TARBALL_IN", &tarball)
                .env("OUT_DIR", &out_canon),
            "stage1 native build",
        )?;
    } else {
        run_status(
            Command::new("docker")
                .args(["run", "--rm"])
                .args(["-e", &format!("SOURCE_DATE_EPOCH={epoch}")])
                .args(["-e", &format!("UBOOT_VERSION={}", env.uboot_version)])
                .args(["-e", "STAGE1_DIR=/repo/boot/stage1"])
                .args(["-e", &format!("TARBALL_IN=/tarball/{}", env.tarball_name)])
                .args(["-e", "OUT_DIR=/out"])
                .args(["-e", &format!("HOST_UID={uid}")])
                .args(["-e", &format!("HOST_GID={gid}")])
                .args(["-v", &format!("{}:/repo:ro", repo.display())])
                .args([
                    "-v",
                    &format!("{}:/tarball/{}:ro", tarball.display(), env.tarball_name),
                ])
                .args(["-v", &format!("{}:/out", out_canon.display())])
                .arg(&args.docker_image)
                .args(["bash", "-c", STAGE1_BUILD_SH]),
            "stage1 docker build",
        )?;
    }

    let stub = out_canon.join("stage1_stub.bin");
    let uboot = out_canon.join("u-boot.bin");
    let dtb = out_canon.join("dt.dtb");
    let dtb_bytes = fs::metadata(&dtb).map_or(0, |m| m.len());
    let final_bin = out_canon.join("mzd-stage1.bin");

    pack_stage1_bin(
        &stub,
        &uboot,
        &final_bin,
        &env.semver,
        env.abi,
        MZD1_CAPS_DEFAULT,
        env.max_bytes,
        epoch,
    )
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
        epoch
    );
    fs::write(out_canon.join("build-receipt.txt"), receipt)
        .map_err(|e| format!("write receipt: {e}"))?;

    if args.qemu_smoke {
        run_qemu_pic_smoke(&final_bin)?;
    }

    println!(
        "[stage1] DONE: {} ({} B, sha256={})",
        final_bin.display(),
        verified.total_bytes,
        verified.sha256
    );
    Ok(())
}
