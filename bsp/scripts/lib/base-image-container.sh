#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2 (Container Entrypoint): Orchestrates single-stage initramfs + Linux 7.3.7 build phases.
set -euo pipefail
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
export KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC"
export KBUILD_BUILD_USER=mzd-kit
export KBUILD_BUILD_HOST=mzd-kit
export KBUILD_BUILD_VERSION=1
ROOT=/scratch/arm-tools/rootfs

# shellcheck source=bsp/scripts/lib/base-image-container-userspace.sh
source /gl/bsp/scripts/lib/base-image-container-userspace.sh
# shellcheck source=bsp/scripts/lib/base-image-container-initramfs.sh
source /gl/bsp/scripts/lib/base-image-container-initramfs.sh
# shellcheck source=bsp/scripts/lib/base-image-container-pack.sh
source /gl/bsp/scripts/lib/base-image-container-pack.sh
# shellcheck source=bsp/scripts/lib/base-image-container-kernel.sh
source /gl/bsp/scripts/lib/base-image-container-kernel.sh
# shellcheck source=bsp/scripts/lib/base-image-container-verify.sh
source /gl/bsp/scripts/lib/base-image-container-verify.sh
