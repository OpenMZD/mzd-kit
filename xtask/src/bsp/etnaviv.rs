// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-etnaviv`: lean Bookworm ARMv7 Mesa 24.0.9 etnaviv + kmsro GLES2 builder.

use crate::bsp::{
    elf_needed_libs, ensure_safe_out_dir, has_sha1_gnu_build_id, host_uid_gid, run_status,
};
use clap::Args;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

const MESA_VER: &str = "24.0.9";
const MESA_URL: &str = "https://archive.mesa3d.org/mesa-24.0.9.tar.xz";
const MESA_SHA256: &str = "51aa686ca4060e38711a9e8f60c8f1efaa516baf411946ed7f2c265cd582ca4c";

#[derive(Args)]
pub struct BuildEtnavivArgs {
    /// Output overlay directory (default: build/etnaviv-overlay-lean)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Optional output .cpio.gz path
    #[arg(long)]
    pub cpio: Option<PathBuf>,
    /// Docker builder image
    #[arg(long, default_value = "mzd-kernel-builder:release")]
    pub image: String,
    /// Optional ninja job count
    #[arg(long)]
    pub jobs: Option<usize>,
}

const ETNAVIV_CONTAINER_SH: &str = r#"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
NPROC="${JOBS:-$(nproc)}"

apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils meson ninja-build python3-mako python3-yaml pkg-config \
  gcc-arm-linux-gnueabihf g++-arm-linux-gnueabihf \
  libdrm-dev:armhf libdrm2:armhf zlib1g-dev:armhf >/dev/null

mkdir -p /tmp/mesa-src /tmp/mesa-build /tmp/mesa-install
curl -fsSL --proto '=https' --proto-redir '=https' "${MESA_TARBALL_URL}" -o /tmp/mesa.tar.xz
printf '%s  /tmp/mesa.tar.xz\n' "${MESA_TARBALL_SHA256}" | sha256sum -c -
tar -xf /tmp/mesa.tar.xz -C /tmp/mesa-src --strip-components=1

cat > /usr/local/bin/armhf-pkg-config << 'PKGEOF'
#!/bin/sh
export PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

cat > /tmp/armhf-cross.ini << 'CROSS'
[binaries]
c = 'arm-linux-gnueabihf-gcc'
cpp = 'arm-linux-gnueabihf-g++'
ar = 'arm-linux-gnueabihf-ar'
strip = 'arm-linux-gnueabihf-strip'
pkgconfig = '/usr/local/bin/armhf-pkg-config'
pkg-config = '/usr/local/bin/armhf-pkg-config'

[properties]
needs_exe_wrapper = true
pkg_config_libdir = '/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig'

[built-in options]
c_args = ['-mcpu=cortex-a9', '-mfpu=neon', '-mfloat-abi=hard', '-Os', '-ffunction-sections', '-fdata-sections', '-fmerge-all-constants']
cpp_args = ['-mcpu=cortex-a9', '-mfpu=neon', '-mfloat-abi=hard', '-Os', '-ffunction-sections', '-fdata-sections', '-fmerge-all-constants', '-fno-exceptions', '-fno-rtti']
c_link_args = ['-Wl,--gc-sections', '-Wl,--build-id=sha1']
cpp_link_args = ['-Wl,--gc-sections', '-Wl,--build-id=sha1']

[host_machine]
system = 'linux'
cpu_family = 'arm'
cpu = 'armv7l'
endian = 'little'
CROSS

MESON_EXTRA=()
OPT_FILE="/tmp/mesa-src/meson.options"
[ -f "$OPT_FILE" ] || OPT_FILE="/tmp/mesa-src/meson_options.txt"
grep -Fq "'xmlconfig'" "$OPT_FILE" && MESON_EXTRA+=("-Dxmlconfig=disabled")
grep -Fq "'expat'" "$OPT_FILE" && MESON_EXTRA+=("-Dexpat=disabled")
grep -Fq "'gallium-rusticl'" "$OPT_FILE" && MESON_EXTRA+=("-Dgallium-rusticl=false")
grep -Fq "'video-codecs'" "$OPT_FILE" && MESON_EXTRA+=("-Dvideo-codecs=")

PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig \
meson setup /tmp/mesa-build /tmp/mesa-src \
  --cross-file /tmp/armhf-cross.ini --prefix=/usr --libdir=lib/arm-linux-gnueabihf \
  --buildtype=minsize -Dstrip=true -Dplatforms= -Degl-native-platform=drm \
  -Dgallium-drivers=etnaviv,kmsro -Dvulkan-drivers= -Dglx=disabled -Dopengl=false \
  -Dgles1=disabled -Dgles2=enabled -Degl=enabled -Dgbm=enabled -Dglvnd=false \
  -Dshared-glapi=enabled -Dllvm=disabled -Dshared-llvm=disabled -Ddraw-use-llvm=false \
  -Dlibunwind=disabled -Dlmsensors=disabled -Dzstd=disabled -Dshader-cache=enabled \
  -Dgallium-vdpau=disabled -Dgallium-va=disabled -Dgallium-omx=disabled \
  -Dgallium-xa=disabled -Dgallium-nine=false -Dgallium-opencl=disabled \
  -Dosmesa=false -Dperfetto=false -Dvalgrind=disabled -Dbuild-tests=false "${MESON_EXTRA[@]}"

ninja -C /tmp/mesa-build -j"${NPROC}"
DESTDIR=/tmp/mesa-install ninja -C /tmp/mesa-build install >/dev/null

rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri /out/usr/share/greenlight

for sys_so in libdrm.so.2 libz.so.1; do
  found=""
  for d in /usr/lib/arm-linux-gnueabihf /lib/arm-linux-gnueabihf; do
    [ -e "${d}/${sys_so}" ] && { found="${d}/${sys_so}"; break; }
  done
  [ -n "$found" ] || { echo "ERROR: missing ${sys_so}" >&2; exit 1; }
  cp -L "$found" "/out/usr/lib/arm-linux-gnueabihf/${sys_so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${sys_so}" 2>/dev/null || true
done

for so in libgbm.so.1 libEGL.so.1 libGLESv2.so.2 libglapi.so.0; do
  cp -L "/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/${so}" "/out/usr/lib/arm-linux-gnueabihf/${so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${so}" 2>/dev/null || true
done

DRI_SRC="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri"
cp -L "${DRI_SRC}/etnaviv_dri.so" /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so
arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so 2>/dev/null || true
ln -f /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so
chmod 755 /out/usr/lib/arm-linux-gnueabihf/*.so* /out/usr/lib/arm-linux-gnueabihf/dri/*.so

cat > /out/usr/share/greenlight/mesa-profile.txt << MEOF
profile=bookworm
mesa_ver=${MESA_VER}
layout=dri-megadriver
opengl=false
xmlconfig=disabled
shader_cache=enabled
MEOF

if [ -n "${CPIO_NAME:-}" ]; then
  (cd /out && LC_ALL=C find . -mindepth 1 -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null | gzip -n -9 -c > "/cpio_out/${CPIO_NAME}")
fi
chown -R "${HOST_UID}:${HOST_GID}" /out ${CPIO_NAME:+/cpio_out/"$CPIO_NAME"} 2>/dev/null || true
"#;

pub fn run(repo: &Path, args: &BuildEtnavivArgs) -> Result<(), String> {
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/etnaviv-overlay-lean"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();

    let mut cmd = Command::new("docker");
    cmd.args(["run", "--rm", "-v"])
        .arg(format!("{}:/out", out_canon.display()))
        .args(["-e", &format!("MESA_VER={MESA_VER}")])
        .args(["-e", &format!("MESA_TARBALL_URL={MESA_URL}")])
        .args(["-e", &format!("MESA_TARBALL_SHA256={MESA_SHA256}")])
        .args(["-e", &format!("HOST_UID={uid}")])
        .args(["-e", &format!("HOST_GID={gid}")]);
    if let Some(j) = args.jobs {
        cmd.args(["-e", &format!("JOBS={j}")]);
    }
    if let Some(ref cpio_path) = args.cpio {
        let parent = cpio_path.parent().unwrap_or_else(|| Path::new("."));
        let parent_canon = ensure_safe_out_dir(parent, "--cpio parent", true)?;
        let fname = cpio_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid --cpio path: {}", cpio_path.display()))?;
        cmd.args(["-v", &format!("{}:/cpio_out", parent_canon.display())])
            .args(["-e", &format!("CPIO_NAME={fname}")]);
    }
    cmd.arg(&args.image)
        .args(["bash", "-c", ETNAVIV_CONTAINER_SH]);
    run_status(&mut cmd, "build-etnaviv docker")?;

    // Pure-Rust verification via goblin: 20-byte SHA-1 NT_GNU_BUILD_ID + zero expat/LLVM/X11/Wayland
    let dri_path = out_canon.join("usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so");
    if !has_sha1_gnu_build_id(&dri_path)? {
        return Err("etnaviv_dri.so missing 20-byte SHA-1 NT_GNU_BUILD_ID".to_string());
    }
    let lib_root = out_canon.join("usr/lib/arm-linux-gnueabihf");
    let mut staged_sonames = BTreeSet::new();
    let mut elfs = Vec::new();
    for ent in WalkDir::new(&lib_root).into_iter().filter_map(Result::ok) {
        if ent.file_type().is_file() {
            if let Some(name) = ent.file_name().to_str() {
                staged_sonames.insert(name.to_string());
            }
            elfs.push(ent.into_path());
        }
    }
    const BASE_OK: &[&str] = &[
        "libc.so.6",
        "libm.so.6",
        "libdl.so.2",
        "libpthread.so.0",
        "librt.so.1",
        "libgcc_s.so.1",
        "libstdc++.so.6",
        "ld-linux-armhf.so.3",
    ];
    const FORBIDDEN: &[&str] = &[
        "libLLVM",
        "libz3",
        "libicu",
        "libxml2",
        "libexpat",
        "libxcb",
        "libX11",
        "libwayland",
        "libsensors",
    ];
    for p in &elfs {
        for dep in elf_needed_libs(p)? {
            if FORBIDDEN.iter().any(|b| dep.starts_with(b)) {
                return Err(format!("forbidden dependency `{dep}` in {}", p.display()));
            }
            if !staged_sonames.contains(&dep) && !BASE_OK.contains(&dep.as_str()) {
                return Err(format!(
                    "unresolved non-base DT_NEEDED `{dep}` in {}",
                    p.display()
                ));
            }
        }
    }
    println!(
        "ETNAVIV_OVERLAY_OK: {} (Mesa {MESA_VER}, {} libs verified, SHA-1 build-id OK)",
        out_canon.display(),
        elfs.len()
    );
    Ok(())
}
