#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Container staging script for Debian .deb etnaviv comparison profiles (trixie-deb | bookworm-deb).
set -euo pipefail

case "${1:-}" in
  trixie)
export DEBIAN_FRONTEND=noninteractive
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends python3 binutils-arm-linux-gnueabihf cpio gzip >/dev/null
mkdir -p /tmp/debs /tmp/root
cd /tmp/debs
apt-get download \
  libdrm2:armhf libgbm1:armhf libegl1:armhf libegl-mesa0:armhf libglvnd0:armhf \
  libgles2:armhf mesa-libgallium:armhf libgl1-mesa-dri:armhf libexpat1:armhf zlib1g:armhf >/dev/null
for deb in *.deb; do dpkg-deb -x "$deb" /tmp/root; done
rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf /out/usr/share/greenlight
cp -a /tmp/root/usr/lib/arm-linux-gnueabihf/. /out/usr/lib/arm-linux-gnueabihf/
printf "profile=trixie\nmesa_ver=debian-trixie-deb\nlayout=trixie-deb\nshader_cache=enabled\n" > /out/usr/share/greenlight/mesa-profile.txt
(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
    ;;
  bookworm)
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
mkdir -p /tmp/debs /tmp/root
cd /tmp/debs

apt-get download \
  libdrm2:armhf libdrm-amdgpu1:armhf libdrm-nouveau2:armhf libdrm-radeon1:armhf libdrm-etnaviv1:armhf \
  libgbm1:armhf libegl1:armhf libegl-mesa0:armhf libglvnd0:armhf \
  libgles2:armhf libglapi-mesa:armhf libgl1-mesa-dri:armhf \
  libwayland-server0:armhf libwayland-client0:armhf libxcb1:armhf libxcb-dri3-0:armhf \
  libxcb-present0:armhf libxcb-sync1:armhf libxcb-xfixes0:armhf libxcb-randr0:armhf \
  libxshmfence1:armhf libx11-xcb1:armhf libx11-6:armhf libxau6:armhf libxdmcp6:armhf \
  libxfixes3:armhf libxcb-dri2-0:armhf libxcb-shm0:armhf libsensors5:armhf \
  libllvm15:armhf libz3-4:armhf libedit2:armhf libbsd0:armhf libmd0:armhf \
  libxml2:armhf libicu72:armhf libatomic1:armhf \
  zlib1g:armhf libzstd1:armhf libexpat1:armhf libelf1:armhf libffi8:armhf libtinfo6:armhf liblzma5:armhf >/dev/null

for deb in *.deb; do
  dpkg-deb -x "$deb" /tmp/root
done

rm -rf /out/*
mkdir -p /out/usr/lib/arm-linux-gnueabihf/dri /out/usr/share/glvnd/egl_vendor.d /out/usr/share/drirc.d
cp -f /tmp/root/usr/share/glvnd/egl_vendor.d/50_mesa.json /out/usr/share/glvnd/egl_vendor.d/50_mesa.json
[ -f /tmp/root/usr/share/drirc.d/00-mesa-defaults.conf ] && \
  cp -f /tmp/root/usr/share/drirc.d/00-mesa-defaults.conf /out/usr/share/drirc.d/00-mesa-defaults.conf

python3 - << "PYEOF"
import os, shutil, subprocess

root = "/tmp/root"
base_ok = set(os.environ["BASE_ROOTFS_LIBS"].split())
search_dirs = [os.path.join(root, "usr/lib/arm-linux-gnueabihf"), os.path.join(root, "lib/arm-linux-gnueabihf")]
seeds = [
    ("libdrm.so.2", "usr/lib/arm-linux-gnueabihf/libdrm.so.2"),
    ("libgbm.so.1", "usr/lib/arm-linux-gnueabihf/libgbm.so.1"),
    ("libEGL.so.1", "usr/lib/arm-linux-gnueabihf/libEGL.so.1"),
    ("libEGL_mesa.so.0", "usr/lib/arm-linux-gnueabihf/libEGL_mesa.so.0"),
    ("libGLESv2.so.2", "usr/lib/arm-linux-gnueabihf/libGLESv2.so.2"),
    ("libglapi.so.0", "usr/lib/arm-linux-gnueabihf/libglapi.so.0"),
    ("dri/etnaviv_dri.so", "usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so"),
    ("dri/imx-drm_dri.so", "usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so"),
]

def needed(p):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True, stderr=subprocess.DEVNULL)
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]

seen, inodes, missing = set(), {}, set()
queue = [(name, os.path.join(root, rel)) for name, rel in seeds]
total_bytes = 0
unique_count = 0

while queue:
    name, path = queue.pop(0)
    if name in seen:
        continue
    seen.add(name)
    real = os.path.realpath(path)
    st = os.stat(real)
    dst = os.path.join("/out/usr/lib/arm-linux-gnueabihf", name)
    if st.st_ino in inodes:
        os.link(inodes[st.st_ino], dst)
    else:
        shutil.copy2(real, dst)
        os.chmod(dst, 0o755)
        inodes[st.st_ino] = dst
        total_bytes += st.st_size
        unique_count += 1
    for dep in needed(real):
        if dep in seen or dep in base_ok:
            continue
        found = next((os.path.join(d, dep) for d in search_dirs if os.path.exists(os.path.join(d, dep)) or os.path.islink(os.path.join(d, dep))), None)
        if found:
            queue.append((dep, found))
        else:
            missing.add(dep)

print(f"Bookworm .deb overlay: {unique_count} unique ELF libs, {total_bytes/1024/1024:.2f} MiB uncompressed, missing={sorted(missing)}")
if missing:
    raise SystemExit(1)
PYEOF

(cd /out && find . -mindepth 1 -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9 > "/cpio_out/${CPIO_NAME}")
ls -lh "/cpio_out/${CPIO_NAME}"
    ;;
  *)
    echo "ERROR: etnaviv-deb.sh requires 'trixie' or 'bookworm'" >&2
    exit 2
    ;;
esac
