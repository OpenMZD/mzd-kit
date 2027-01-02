#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
D=$(cd "$(dirname "$0")" && pwd -P)
T="/tmp/mzd-bootstrap.$$"
(umask 077 && cp -f "$D/mzd-bootstrap/mzd-bootstrap" "$T" && chmod 700 "$T") && exec "$T" usb-entry --usb-dir "$D" --self-bin "$T" "$@"
