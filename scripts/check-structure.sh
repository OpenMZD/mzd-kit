#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Enforces structural LOC ceilings and monotonic Clippy suppression ratchets
# across the mzd-kit workspace (`scripts/structure-ratchet.json`).
#
# Usage:
#   ./scripts/check-structure.sh [--ratchet <PATH>] [--dump-baseline]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

if ! command -v python3 >/dev/null 2>&1; then
  echo "ERROR: python3 is required for scripts/check-structure.sh" >&2
  exit 1
fi

exec python3 "${SCRIPT_DIR}/lib/check_structure.py" --repo-root "${REPO_DIR}" "$@"
