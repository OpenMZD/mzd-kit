# SPDX-License-Identifier: GPL-3.0-or-later
"""Gate [15/20] helper: cross-repo vault, runtime socket & CPRX_* seam parity."""

from __future__ import annotations

import glob
import os
import pathlib
import re
import shlex
import sys

VAULT_CONSTS = {
    "DEFAULT_BLUEZ_RUNTIME_DIR": "/var/lib/bluetooth",
    "DEFAULT_CARPLAY_RUNTIME_DIR": "/var/lib/greenlight/carplay",
    "DEFAULT_GUEST_RUNTIME_ROOT": "/var/lib/mzd/guest",
}

PROTO_CONSTS = {
    "DEFAULT_RUN_DIR": "/run/mzd",
    "STATE_SHM_FILE": "state.shm",
    "CAM_SHM_FILE": "camera.shm",
    "INPUT_SOCK_FILE": "input.sock",
    "HAL_SOCK_FILE": "hal.sock",
    "CAMERA_SOCK_FILE": "camera.sock",
    "VIDEO_SOCK_FILE": "video.sock",
    "VPU_STREAM_SOCK_FILE": "vpu-stream.sock",
    "HEALTHY_FILE": "healthy",
}

REQUIRED_CPRX = frozenset(
    {
        "CPRX_RUN_DIR",
        "CPRX_CONTROL_SOCK",
        "CPRX_HID_SOCK",
        "CPRX_VPU_SOCK",
        "CPRX_HOMEKIT",
        "CPRX_BT_CACHE",
        "CPRX_NAME",
        "CPRX_BSSID",
        "CPRX_BT_MAC",
        "CPRX_CHANNEL",
        "CPRX_IFACE",
        "CPRX_SSID",
        "CPRX_PASS",
        "CPRX_PRIMARY_INPUT",
        "CPRX_OEM_RETURN_TAKE_SCREEN",
    }
)

# Exact cprxd v0.4.1 EnvConfig::from_env() (IPC_V1.md §7) production allowlist.
# Fail-closed bench-only opt-ins (CPRX_BENCH_GPS, CPRX_BENCH_KEYS) are
# intentionally excluded so production cprxd.sh can never export them.
ALLOWED_CPRX = REQUIRED_CPRX | frozenset(
    {
        "CPRX_BT_ALIAS",  # cprxd.sh compat alias exported alongside CPRX_NAME
        "CPRX_AC_HOME_MODE",
        "CPRX_ADVERTISE_AAC_LC",
        "CPRX_ALSA_DEV",
        "CPRX_BOSE_SPLIT",
        "CPRX_BT_COEX_PATH",
        "CPRX_BT_DISABLE_ON_IAP2",
        "CPRX_BT_LIB_DIR",
        "CPRX_BT_MANAGE_AGENT",
        "CPRX_BT_MANAGE_DISCOVERABLE",
        "CPRX_DISPLAY_FEATURES",
        "CPRX_EV_AC_VO",
        "CPRX_EV_STOP_WAIT",
        "CPRX_GPS_SOCK",
        "CPRX_HCI",
        "CPRX_HEIGHT",
        "CPRX_HID_MT",
        "CPRX_IAP2_CALL_STATE",
        "CPRX_IAP2_ROUTE_GUIDANCE",
        "CPRX_KNOB_MODE",
        "CPRX_MAX_FPS",
        "CPRX_MFI_BUS",
        "CPRX_MFI_CERT_CACHE",
        "CPRX_MFI_SAP_BIT26",
        "CPRX_MIC_TX_SNDBUF",
        "CPRX_OEM_ICON_DIR",
        "CPRX_OEM_ICON_LABEL",
        "CPRX_RIGHT_HAND_DRIVE",
        "CPRX_RTSP_PORT",
        "CPRX_SCREEN_RCVBUF",
        "CPRX_SOFT_HOME_XY",
        "CPRX_START_AUDIO_OUTPUT_UNREADY",
        "CPRX_TELEPHONY_AEC",
        "CPRX_TIMESYNC_BOOST_MS",
        "CPRX_TIMESYNC_STARTUP_MS",
        "CPRX_TIMESYNC_STEADY_MS",
        "CPRX_TOUCH_COALESCE",
        "CPRX_TOUCH_RESAMPLE",
        "CPRX_TOUCH_RS_LATENCY_US",
        "CPRX_TOUCH_RS_MAX_PRED_US",
        "CPRX_TOUCH_RS_PHASE_US",
        "CPRX_VERBOSE",
        "CPRX_WIDTH",
        "CPRX_WIFI_IAP2",
    }
)


def parse_exported_cprx(cprxd_sh: str) -> set[str]:
    """Parse POSIX `export` statements and inline per-command env prefixes via shlex.

    Handles inline (`export CPRX_FOO=1`), two-step (`CPRX_FOO=1; export CPRX_FOO`),
    bare (`export CPRX_FOO`), multi-var with command substitution
    (`export A=$(echo 1) CPRX_FOO=2`), and inline command env prefixes
    (`CPRX_FOO=1 exec cprxd`) without false positives on standalone shell
    variables (e.g. `CPRX_ROOT=...`), comments, or strings.
    """
    exported_cprx: set[str] = set()
    shell_prefix_words = {"then", "else", "do", "!", "{", "elif"}
    lex = shlex.shlex(cprxd_sh, posix=True, punctuation_chars=";&|()\n")
    lex.whitespace = " \t\r"
    lex.whitespace_split = True
    lex.commenters = "#"
    in_export = False
    cmd_start = True
    pending_env: list[str] = []
    stack: list[tuple[bool, bool, list[str]]] = []
    for tok in lex:
        if not tok:
            cmd_start = False
            continue
        if tok[0] in ";&|()\n":
            for ch in tok:
                if ch == "(":
                    stack.append((in_export, cmd_start, pending_env))
                    in_export = False
                    cmd_start = True
                    pending_env = []
                elif ch == ")":
                    if stack:
                        in_export, cmd_start, pending_env = stack.pop()
                    else:
                        in_export = False
                        cmd_start = True
                        pending_env = []
                else:
                    in_export = False
                    cmd_start = True
                    pending_env = []
            continue
        if cmd_start:
            if tok in shell_prefix_words:
                continue
            if re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", tok):
                pending_env.append(tok.split("=", 1)[0])
                continue
            for pname in pending_env:
                if re.match(r"^CPRX_[A-Z0-9_]+$", pname):
                    exported_cprx.add(pname)
            pending_env = []
            if tok == "export":
                in_export = True
                cmd_start = False
                continue
            cmd_start = False
            continue
        if in_export:
            if tok.startswith("-"):
                continue
            name = tok.split("=", 1)[0]
            if re.match(r"^CPRX_[A-Z0-9_]+$", name):
                exported_cprx.add(name)
        elif tok == "{":
            cmd_start = True
    return exported_cprx


def audit_seam_contract(root: str) -> tuple[int, list[str]]:
    errs: list[str] = []

    def read_req(rel: str) -> str:
        paths = sorted(glob.glob(os.path.join(root, rel))) if "*" in rel else [os.path.join(root, rel)]
        files = [p for p in paths if os.path.isfile(p)]
        if not files:
            errs.append(f"missing required seam contract file: {rel}")
            return ""
        return "\n".join(pathlib.Path(p).read_text(encoding="utf-8") for p in files)

    vault_rs = read_req("bsp/daemons/mzd-persist/src/vault.rs")
    init_sh = read_req("bsp/mazda-gen1/init/init") + "\n" + read_req("bsp/mazda-gen1/init/lib-init-*.sh")
    lib_fast = (
        read_req("bsp/mazda-gen1/init/lib-boot-fast.sh")
        + "\n"
        + read_req("bsp/mazda-gen1/init/lib-identity.sh")
        + "\n"
        + read_req("bsp/mazda-gen1/init/lib-boot-*.sh")
    )
    lib_rt = read_req("bsp/mazda-gen1/init/lib-runtime.sh") + "\n" + read_req("bsp/mazda-gen1/init/lib-runtime-*.sh")
    cprxd_sh = read_req("bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh")
    stick_sh = read_req("scripts/verify-consumer-stick.sh")
    proto_rs = read_req("sdk/crates/mzd-protocol/src/lib.rs")
    mzdd_main = read_req("mzdd/crates/mzdd/src/main.rs")
    mzdd_srv = read_req("mzdd/crates/mzdd-core/src/server.rs")

    # 1. Canonical Persistent Vault Paths SSOT
    for cname, expected in VAULT_CONSTS.items():
        m = re.search(rf'pub\s+const\s+{cname}\s*:\s*&str\s*=\s*"([^"]+)"', vault_rs)
        if not m or m.group(1) != expected:
            errs.append(f"vault.rs {cname} mismatch (expected {expected!r}, got {m.group(1) if m else None!r})")

    for vpath in ("/var/lib/bluetooth", "/var/lib/greenlight/carplay", "/var/lib/mzd/guest"):
        if vpath not in init_sh:
            errs.append(f"bsp/mazda-gen1/init/init missing canonical vault path {vpath}")
    for label, text in (("lib-boot-fast.sh", lib_fast), ("lib-runtime.sh", lib_rt)):
        for vpath in ("/var/lib/bluetooth", "/var/lib/greenlight/carplay"):
            if vpath not in text:
                errs.append(f"bsp/mazda-gen1/init/{label} missing canonical vault path {vpath}")
        if "/var/lib/mzd/cprxd" in text:
            errs.append(f"bsp/mazda-gen1/init/{label} references retired unpersisted /var/lib/mzd/cprxd")
    if "/var/lib/mzd/cprxd" in init_sh:
        errs.append("bsp/mazda-gen1/init/init references retired unpersisted /var/lib/mzd/cprxd")
    if 'STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"' not in cprxd_sh:
        errs.append("cprxd.sh STATE_DIR must point to canonical ${CPRX_ROOT}/var/lib/greenlight/carplay")
    if 'BLUEZ_DIR="${CPRX_ROOT}/var/lib/bluetooth"' not in cprxd_sh:
        errs.append("cprxd.sh BLUEZ_DIR must point to canonical ${CPRX_ROOT}/var/lib/bluetooth")
    cprxd_active = "\n".join(ln for ln in cprxd_sh.splitlines() if not ln.lstrip().startswith("#"))
    if re.search(
        r"(?:^|[;\s])STATE_DIR\s*=[^\n]*/var/lib/mzd/cprxd\b|"
        r"\bCPRX_(?:HOMEKIT|BT_CACHE)\s*=[^\n]*/var/lib/mzd/cprxd\b|"
        r"\bmkdir\b[^\n]*/var/lib/mzd/cprxd\b",
        cprxd_active,
    ):
        errs.append("cprxd.sh assigns STATE_DIR/CPRX_HOMEKIT/CPRX_BT_CACHE or mkdir into unpersisted /var/lib/mzd/cprxd")
    if "/var/lib/greenlight/carplay" not in stick_sh or "/var/lib/mzd/cprxd" not in stick_sh:
        errs.append("scripts/verify-consumer-stick.sh missing canonical CarPlay vault enforcement")

    # 2. Canonical /run/mzd/* & /run/cprxd/* Socket & SHM Paths SSOT
    for cname, expected in PROTO_CONSTS.items():
        m = re.search(rf'pub\s+const\s+{cname}\s*:\s*&str\s*=\s*"([^"]+)"', proto_rs)
        if not m or m.group(1) != expected:
            errs.append(f"mzd-protocol {cname} mismatch (expected {expected!r}, got {m.group(1) if m else None!r})")

    for req_path in (
        "/run/mzd",
        "/run/mzd/video.sock",
        "/run/mzd/vpu-stream.sock",
        "/run/mzd/camera.sock",
        "/run/mzd/healthy",
    ):
        if req_path not in init_sh:
            errs.append(f"bsp/mazda-gen1/init/init missing canonical runtime endpoint {req_path}")
    for sym in ("STATE_SHM_FILE", "INPUT_SOCK_FILE", "HAL_SOCK_FILE", "HEALTHY_FILE"):
        if sym not in mzdd_srv:
            errs.append(f"mzdd-core/src/server.rs missing mzd_protocol::{sym} endpoint constant")
    if "CAM_SHM_FILE" not in mzdd_main:
        errs.append("mzdd/src/main.rs missing mzd_protocol::CAM_SHM_FILE endpoint constant")
    for req_cprx in (
        "export CPRX_RUN_DIR=/run/cprxd",
        "export CPRX_CONTROL_SOCK=/run/cprxd/control.sock",
        "export CPRX_HID_SOCK=/run/cprxd/hid.sock",
        "export CPRX_VPU_SOCK=/run/mzd/vpu-stream.sock",
    ):
        if req_cprx not in cprxd_sh:
            errs.append(f"cprxd.sh missing canonical socket contract line: {req_cprx}")
    if re.search(r"export\s+CPRX_(?:RUN_DIR|CONTROL_SOCK|HID_SOCK)\s*=\s*[\"\x27]?/run/mzd\b", cprxd_active):
        errs.append("cprxd.sh violates sidecar quarantine by placing CPRX_RUN_DIR/CONTROL_SOCK/HID_SOCK under /run/mzd")

    # 3. Sidecar CPRX_* Env Var Allowlist Parity (cprxd.sh <-> cprxd v0.4.1)
    exported_cprx = parse_exported_cprx(cprxd_sh)
    missing_cprx = sorted(REQUIRED_CPRX - exported_cprx)
    unknown_cprx = sorted(exported_cprx - ALLOWED_CPRX)
    if missing_cprx:
        errs.append("cprxd.sh missing required cprxd v0.4.1 exports: " + ", ".join(missing_cprx))
    if unknown_cprx:
        errs.append("cprxd.sh exports unknown/non-allowlisted CPRX_* env var(s): " + ", ".join(unknown_cprx))

    if errs:
        return 1, ["SEAM_ERR:" + e for e in errs]
    return 0, [f"SEAM_OK:vaults=3,sockets=9,cprx_exports={len(exported_cprx)}"]


def main(argv: list[str]) -> int:
    if len(argv) != 1 or not argv[0]:
        print("SEAM_ERR:usage_seam_contract_requires_repo_root")
        return 2
    rc, lines = audit_seam_contract(argv[0])
    print("\n".join(lines))
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
