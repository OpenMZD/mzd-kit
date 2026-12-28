#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Container build script: lean Bookworm armhf Mesa etnaviv+kmsro (GLES2-only, zero expat).
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
NPROC="${JOBS:-$(nproc)}"

echo "[1/4] Installing Meson cross-build prerequisites + Bookworm armhf libdrm-dev/zlib (NO expat)..."
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils \
  meson ninja-build python3-mako python3-yaml pkg-config \
  gcc-arm-linux-gnueabihf g++-arm-linux-gnueabihf \
  libdrm-dev:armhf libdrm2:armhf zlib1g-dev:armhf >/dev/null

echo "[2/4] Downloading Mesa ${MESA_VER} source tarball..."
mkdir -p /tmp/mesa-src /tmp/mesa-build /tmp/mesa-install
curl -fsSL --proto "=https,http" --proto-redir "=https,http" "${MESA_TARBALL_URL}" -o /tmp/mesa.tar
if [ -n "${MESA_TARBALL_SHA256}" ]; then
  printf "%s  /tmp/mesa.tar\n" "${MESA_TARBALL_SHA256}" | sha256sum -c -
fi
tar -xf /tmp/mesa.tar -C /tmp/mesa-src --strip-components=1

cat > /usr/local/bin/armhf-pkg-config << "PKGEOF"
#!/bin/sh
export PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

cat > /tmp/armhf-cross.ini << "CROSS"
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

echo "[3/4] Cross-compiling lean Mesa ${MESA_VER} (etnaviv + kmsro, GLES2-only, ZERO expat/LLVM/X11/Wayland, shader-cache=enabled)..."
MESON_EXTRA_OPTS=()
OPT_FILE="/tmp/mesa-src/meson.options"
[ -f "$OPT_FILE" ] || OPT_FILE="/tmp/mesa-src/meson_options.txt"
grep -Fq "'xmlconfig'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dxmlconfig=disabled")
grep -Fq "'expat'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dexpat=disabled")
grep -Fq "'gallium-rusticl'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-rusticl=false")
grep -Fq "'video-codecs'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dvideo-codecs=")

PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig \
meson setup /tmp/mesa-build /tmp/mesa-src \
  --cross-file /tmp/armhf-cross.ini \
  --prefix=/usr \
  --libdir=lib/arm-linux-gnueabihf \
  --buildtype=minsize \
  -Dstrip=true \
  -Dplatforms= \
  -Degl-native-platform=drm \
  -Dgallium-drivers=etnaviv,kmsro \
  -Dvulkan-drivers= \
  -Dglx=disabled \
  -Dopengl=false \
  -Dgles1=disabled \
  -Dgles2=enabled \
  -Degl=enabled \
  -Dgbm=enabled \
  -Dglvnd=false \
  -Dshared-glapi=enabled \
  -Dllvm=disabled \
  -Dshared-llvm=disabled \
  -Ddraw-use-llvm=false \
  -Dlibunwind=disabled \
  -Dlmsensors=disabled \
  -Dzstd=disabled \
  -Dshader-cache=enabled \
  -Dgallium-vdpau=disabled \
  -Dgallium-va=disabled \
  -Dgallium-omx=disabled \
  -Dgallium-xa=disabled \
  -Dgallium-nine=false \
  -Dgallium-opencl=disabled \
  -Dosmesa=false \
  -Dperfetto=false \
  -Dvalgrind=disabled \
  -Dbuild-tests=false \
  "${MESON_EXTRA_OPTS[@]}"

ninja -C /tmp/mesa-build -j"${NPROC}"
DESTDIR=/tmp/mesa-install ninja -C /tmp/mesa-build install >/dev/null

echo "[4/4] Staging minimal stripped runtime overlay + verifying ELF DT_NEEDED, SHA-1 build-id & zero-expat closure..."
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri /out/usr/share/greenlight

# Stage libdrm.so.2 + libz.so.1 (zlib used by Mesa on-disk shader cache) from Bookworm armhf — NO libexpat.so.1!
for sys_so in libdrm.so.2 libz.so.1; do
  found=""
  for d in /usr/lib/arm-linux-gnueabihf /lib/arm-linux-gnueabihf; do
    if [ -e "${d}/${sys_so}" ]; then
      found="${d}/${sys_so}"
      break
    fi
  done
  if [ -z "$found" ]; then
    echo "ERROR: expected armhf runtime library missing: ${sys_so}" >&2
    exit 1
  fi
  cp -L "$found" "/out/usr/lib/arm-linux-gnueabihf/${sys_so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${sys_so}" 2>/dev/null || true
done

# Stage lean Mesa GBM / EGL / GLES2 / glapi libraries (resolving versioned SONAME targets)
for so in libgbm.so.1 libEGL.so.1 libGLESv2.so.2 libglapi.so.0; do
  src="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/${so}"
  if [ ! -e "$src" ]; then
    echo "ERROR: expected Mesa library missing: $src" >&2
    exit 1
  fi
  cp -L "$src" "/out/usr/lib/arm-linux-gnueabihf/${so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${so}" 2>/dev/null || true
done

# Stage DRI driver with preserved hardlink between etnaviv_dri.so and imx-drm_dri.so (kmsro!)
DRI_SRC="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri"
if [ ! -e "${DRI_SRC}/etnaviv_dri.so" ] || [ ! -e "${DRI_SRC}/imx-drm_dri.so" ]; then
  echo "ERROR: missing etnaviv_dri.so or imx-drm_dri.so in ${DRI_SRC}" >&2
  ls -la "${DRI_SRC}" >&2 || true
  exit 1
fi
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

# Verify 20-byte GNU SHA-1 build-id (required by etnaviv_disk_cache.c build_id_length == 20)
if ! arm-linux-gnueabihf-readelf -n /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so | grep -Eq "0x00000014[[:space:]]+NT_GNU_BUILD_ID"; then
  echo "FAIL: missing 20-byte SHA-1 NT_GNU_BUILD_ID on etnaviv_dri.so (required by etnaviv disk shader cache)!" >&2
  exit 1
fi

# Verify ELF closure and guarantee zero expat / LLVM / Z3 / ICU / X11 / Wayland bloat!
python3 - << "PYEOF"
import os, subprocess

base_ok = set(os.environ["BASE_ROOTFS_LIBS"].split())
staged_files = []
inodes = {}
for root, _, files in os.walk("/out/usr/lib/arm-linux-gnueabihf"):
    for f in sorted(files):
        p = os.path.join(root, f)
        st = os.stat(p)
        dup = st.st_ino in inodes
        inodes.setdefault(st.st_ino, []).append(os.path.relpath(p, "/out"))
        staged_files.append((os.path.relpath(p, "/out"), p, st.st_size, dup))

staged_sonames = {os.path.basename(p) for _, p, _, _ in staged_files}
forbidden = ("libLLVM", "libz3", "libicu", "libxml2", "libexpat", "libxcb", "libX11", "libwayland", "libsensors")

print("=== Lean Etnaviv+kmsro Overlay Footprint (Bookworm / Mesa " + os.environ["MESA_VER"] + " GLES2-only) ===")
total_bytes = 0
missing = set()
for rel, p, sz, dup in staged_files:
    note = " (hardlink)" if dup else ""
    if not dup:
        total_bytes += sz
    print(f"  {rel:52s} {sz/1024:8.1f} KiB{note}")
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True)
    for line in out.splitlines():
        if "(NEEDED)" in line and "[" in line:
            dep = line.split("[")[1].split("]")[0]
            if any(dep.startswith(bad) for bad in forbidden):
                raise SystemExit(f"FAIL: forbidden dependency {dep} in {rel}!")
            if dep not in staged_sonames and dep not in base_ok:
                missing.add((rel, dep))

print(f"TOTAL UNIQUE UNCOMPRESSED: {total_bytes/1024/1024:.2f} MiB ({total_bytes} bytes)")
if missing:
    print("WARNING: unresolved non-base DT_NEEDED:", sorted(missing))
    raise SystemExit(1)
print("CLOSURE CHECK: 100% SATISFIED (ZERO expat / LLVM / Z3 / ICU / X11 / Wayland deps, SHA-1 build-id OK!)")
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
