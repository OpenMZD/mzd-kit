#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Container build script: lean Trixie armhf Mesa direct-Gallium etnaviv+kmsro (DT_NEEDED + VERNEED verified).
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
NPROC="${JOBS:-$(nproc)}"

echo "[1/4] Installing Meson cross-build prerequisites + Debian Trixie (13) armhf libdrm-dev/zlib (NO expat)..."
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl xz-utils cpp cpio gzip \
  meson ninja-build python3-mako python3-yaml python3-pycparser pkg-config bison flex \
  gcc-arm-linux-gnueabihf g++-arm-linux-gnueabihf binutils-arm-linux-gnueabihf \
  libc6:armhf libstdc++6:armhf libgcc-s1:armhf \
  libdrm-dev:armhf libdrm2:armhf zlib1g-dev:armhf >/dev/null

echo "[2/4] Downloading Mesa ${MESA_VER} source tarball (${MESA_TARBALL_URL})..."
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
nm = 'arm-linux-gnueabihf-nm'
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

echo "[3/4] Cross-compiling lean Mesa ${MESA_VER} on Debian Trixie (etnaviv + auto-kmsro, GLES2-only, ZERO LLVM/X11/Wayland)..."
# Support both Mesa 25.x (meson_options.txt) and Mesa 26.x (meson.options) option sets cleanly!
MESON_EXTRA_OPTS=()
OPT_FILE="/tmp/mesa-src/meson.options"
[ -f "$OPT_FILE" ] || OPT_FILE="/tmp/mesa-src/meson_options.txt"
grep -Fq "'gallium-vdpau'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-vdpau=disabled")
grep -Fq "'gallium-xa'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-xa=disabled")
grep -Fq "'gallium-nine'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-nine=false")
grep -Fq "'gallium-opencl'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dgallium-opencl=disabled")
grep -Fq "'xmlconfig'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dxmlconfig=disabled")
grep -Fq "'expat'" "$OPT_FILE" && MESON_EXTRA_OPTS+=("-Dexpat=disabled")

PKG_CONFIG_LIBDIR=/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig \
meson setup /tmp/mesa-build /tmp/mesa-src \
  --cross-file /tmp/armhf-cross.ini \
  --prefix=/usr \
  --libdir=lib/arm-linux-gnueabihf \
  --buildtype=minsize \
  -Dstrip=true \
  -Dplatforms= \
  -Dgallium-drivers=etnaviv \
  -Dvulkan-drivers= \
  -Dglx=disabled \
  -Dopengl=false \
  -Dgles1=disabled \
  -Dgles2=enabled \
  -Degl=enabled \
  -Dgbm=enabled \
  -Dglvnd=disabled \
  -Dllvm=disabled \
  -Dshared-llvm=disabled \
  -Dlibunwind=disabled \
  -Dlmsensors=disabled \
  -Dzstd=disabled \
  -Dshader-cache=enabled \
  -Dgallium-va=disabled \
  -Dvideo-codecs= \
  -Dvalgrind=disabled \
  -Dbuild-tests=false \
  "${MESON_EXTRA_OPTS[@]}"

ninja -C /tmp/mesa-build -j"${NPROC}"
DESTDIR=/tmp/mesa-install ninja -C /tmp/mesa-build install >/dev/null

echo "[4/4] Staging minimal stripped Trixie Mesa ${MESA_VER} overlay + verifying DT_NEEDED & VERNEED closure..."
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/gbm /out/usr/share/greenlight /out/usr/share/drirc.d

# Stage libdrm.so.2 + libz.so.1 from Trixie armhf (NO libexpat.so.1 with xmlconfig=disabled)
for sys_so in libdrm.so.2 libz.so.1; do
  found=""
  for d in /usr/lib/arm-linux-gnueabihf /lib/arm-linux-gnueabihf; do
    if [ -e "${d}/${sys_so}" ]; then
      found="${d}/${sys_so}"
      break
    fi
  done
  if [ -z "$found" ]; then
    echo "ERROR: expected Trixie armhf runtime library missing: ${sys_so}" >&2
    exit 1
  fi
  cp -L "$found" "/out/usr/lib/arm-linux-gnueabihf/${sys_so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${sys_so}" 2>/dev/null || true
done

# Stage Mesa 25/26 direct-Gallium libraries (libgallium-*.so, libgbm.so.1, libEGL.so.1, libGLESv2.so.2, gbm/dri_gbm.so)
GALLIUM_SO=$(find /tmp/mesa-install/usr/lib/arm-linux-gnueabihf -maxdepth 1 -type f -name "libgallium-*.so" | head -n 1)
if [ -z "$GALLIUM_SO" ] || [ ! -f "$GALLIUM_SO" ]; then
  echo "ERROR: missing libgallium-*.so in /tmp/mesa-install/usr/lib/arm-linux-gnueabihf" >&2
  find /tmp/mesa-install/usr/lib/arm-linux-gnueabihf -maxdepth 2 -ls >&2
  exit 1
fi
GALLIUM_NAME="$(basename "$GALLIUM_SO")"
cp -L "$GALLIUM_SO" "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}"
arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}" 2>/dev/null || true

for so in libgbm.so.1 libEGL.so.1 libGLESv2.so.2; do
  src="/tmp/mesa-install/usr/lib/arm-linux-gnueabihf/${so}"
  if [ ! -e "$src" ]; then
    echo "ERROR: expected Mesa library missing: $src" >&2
    exit 1
  fi
  cp -L "$src" "/out/usr/lib/arm-linux-gnueabihf/${so}"
  arm-linux-gnueabihf-strip --strip-unneeded "/out/usr/lib/arm-linux-gnueabihf/${so}" 2>/dev/null || true
done

# Mesa 25/26 GBM backend module (dlopened by libgbm.so.1 at runtime)
if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so ]; then
  cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so /out/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so
  arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so 2>/dev/null || true
else
  echo "ERROR: missing Mesa 25/26 GBM backend gbm/dri_gbm.so!" >&2
  exit 1
fi

# Mesa 25.0 may also emit dri/libdril_dri.so + dri/etnaviv_dri.so / imx-drm_dri.so; stage with hardlinks if present
if [ -d /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri ]; then
  mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri
  if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so ]; then
    cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so
    arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so 2>/dev/null || true
    ln -f /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so
    ln -f /out/usr/lib/arm-linux-gnueabihf/dri/libdril_dri.so /out/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so
  fi
fi

# Also stage optional libglapi.so.0 if built (e.g. Mesa 25.0.x)
if [ -e /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/libglapi.so.0 ]; then
  cp -L /tmp/mesa-install/usr/lib/arm-linux-gnueabihf/libglapi.so.0 /out/usr/lib/arm-linux-gnueabihf/libglapi.so.0
  arm-linux-gnueabihf-strip --strip-unneeded /out/usr/lib/arm-linux-gnueabihf/libglapi.so.0 2>/dev/null || true
fi

if [ -f /tmp/mesa-install/usr/share/drirc.d/00-mesa-defaults.conf ]; then
  cp -f /tmp/mesa-install/usr/share/drirc.d/00-mesa-defaults.conf /out/usr/share/drirc.d/00-mesa-defaults.conf
fi
chmod 755 /out/usr/lib/arm-linux-gnueabihf/*.so* /out/usr/lib/arm-linux-gnueabihf/gbm/*.so
[ -d /out/usr/lib/arm-linux-gnueabihf/dri ] && chmod 755 /out/usr/lib/arm-linux-gnueabihf/dri/*.so 2>/dev/null || true

# Verify 20-byte GNU SHA-1 build-id on libgallium-*.so (required by etnaviv disk shader cache)
if ! arm-linux-gnueabihf-readelf -n "/out/usr/lib/arm-linux-gnueabihf/${GALLIUM_NAME}" | grep -Eq "0x00000014[[:space:]]+NT_GNU_BUILD_ID"; then
  echo "FAIL: missing 20-byte SHA-1 NT_GNU_BUILD_ID on ${GALLIUM_NAME}!" >&2
  exit 1
fi

# Verify DT_NEEDED closure, zero bloat, etnaviv+imx-drm driver presence, AND VERNEED vs Trixie VERDEF!
python3 - "$GALLIUM_NAME" << "PYEOF"
import os, re, subprocess, sys

gallium_name = sys.argv[1]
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

# Collect exported VERDEF version tags from Trixie armhf base runtime libraries
trixie_verdef = {}
for lib in ("libc.so.6", "libm.so.6", "libstdc++.so.6", "libgcc_s.so.1", "ld-linux-armhf.so.3"):
    p = f"/usr/lib/arm-linux-gnueabihf/{lib}"
    if not os.path.exists(p):
        p = f"/lib/arm-linux-gnueabihf/{lib}"
    if not os.path.exists(p):
        continue
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", p], text=True)
    in_def = False
    defs = set()
    for line in out.splitlines():
        if "Version definition section" in line:
            in_def = True
            continue
        if "Version needs section" in line or "Version symbols section" in line:
            in_def = False
            continue
        if in_def:
            m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if m:
                defs.add(m.group(1))
    trixie_verdef[lib] = defs

def check_verneed(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True)
    in_need = False
    cur_file = None
    max_versions = {}
    unresolved = []
    for line in out.splitlines():
        if "Version needs section" in line:
            in_need = True
            continue
        if "Version definition section" in line or "Version symbols section" in line:
            in_need = False
            continue
        if not in_need:
            continue
        fm = re.search(r"File:\s+(\S+)", line)
        if fm:
            cur_file = fm.group(1)
            continue
        nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
        if nm and cur_file:
            ver = nm.group(1)
            max_versions.setdefault(cur_file, set()).add(ver)
            if cur_file in trixie_verdef and ver not in trixie_verdef[cur_file]:
                unresolved.append((cur_file, ver))
    return max_versions, unresolved

# Verify etnaviv + generic kmsro drivers are actually compiled into libgallium-*.so!
gallium_path = f"/out/usr/lib/arm-linux-gnueabihf/{gallium_name}"
gallium_bytes = open(gallium_path, "rb").read()
for marker in (b"etnaviv", b"kmsro"):
    if marker not in gallium_bytes:
        raise SystemExit(f"FAIL: required driver string {marker!r} missing from {gallium_name}!")

print("=== Lean Etnaviv+kmsro Overlay Footprint (Debian Trixie / Mesa " + os.environ["MESA_VER"] + ") ===")
total_bytes = 0
missing = set()
all_verneed = {}
ver_errors = []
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
    vn, unres = check_verneed(p)
    for k, vs in vn.items():
        all_verneed.setdefault(k, set()).update(vs)
    for lib, ver in unres:
        ver_errors.append((rel, lib, ver))

def ver_key(v):
    return [int(x) if x.isdigit() else x for x in re.split(r"([0-9]+)", v)]

max_glibc = max((v for v in all_verneed.get("libc.so.6", set()) if re.fullmatch(r"GLIBC_[0-9]+(\.[0-9]+)*", v)), key=ver_key, default="none")
max_glibcxx = max((v for v in all_verneed.get("libstdc++.so.6", set()) if re.fullmatch(r"GLIBCXX_[0-9]+(\.[0-9]+)*", v)), key=ver_key, default="none")
print(f"TOTAL UNIQUE UNCOMPRESSED: {total_bytes/1024/1024:.2f} MiB ({total_bytes} bytes)")
print(f"REQUIRED ABI FLOOR:        libc={max_glibc}, libstdc++={max_glibcxx}")
print("DRIVER SYMBOLS:            etnaviv + kmsro (renderonly) VERIFIED inside " + gallium_name)
if missing:
    print("FAIL: unresolved non-base DT_NEEDED:", sorted(missing))
    raise SystemExit(1)
if ver_errors:
    print("FAIL: unresolved VERNEED against Trixie armhf base libs:", sorted(ver_errors))
    raise SystemExit(1)
print("CLOSURE CHECK: 100% SATISFIED (DT_NEEDED + VERNEED PASS, ZERO LLVM/Z3/ICU/X11/Wayland!)")

mesa_ver = os.environ["MESA_VER"]
with open("/out/usr/share/greenlight/mesa-profile.txt", "w") as f:
    f.write("profile=trixie\n")
    f.write(f"mesa_ver={mesa_ver}\n")
    f.write("layout=direct-gallium\n")
    f.write(f"gallium_so={gallium_name}\n")
    f.write(f"uncompressed_bytes={total_bytes}\n")
    f.write(f"min_glibc={max_glibc}\n")
    f.write(f"min_glibcxx={max_glibcxx}\n")
    f.write("shader_cache=enabled\n")
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
XZ_NAME="${CPIO_NAME%.gz}.xz"
(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | xz --arm --lzma2=preset=9e --check=crc32 > "/cpio_out/${XZ_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}" "/cpio_out/${XZ_NAME}"
