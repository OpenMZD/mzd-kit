#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Section 9d: Opera Dialog3Ctrl JS harness & Direct Stage 2 handoff
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# 9d. Behavioral execution of mzd-oem-prompt.js inside Node against mock Mazda Opera framework
if command -v node >/dev/null 2>&1; then
    if node - "$OEM_JS" << 'NODE_EOF'
const fs = require("fs");
const vm = require("vm");
const assert = require("assert");
const code = fs.readFileSync(process.argv[2], "utf8");

function runScenario(opts) {
  let app = opts.initialApp || "system";
  let ctxt = opts.initialCtxt || "HomeScreen";
  let browserShown = opts.browserShown !== undefined ? opts.browserShown : true;
  const sentMmui = [];
  const dialogs = [];
  const requests = [];
  let ocCancelled = 0;
  const listeners = {};
  let activeDlg = null;

  const baseInput = function () {};
  const baseTrans = function () {};

  const fw = {
    _FWK_STATE_IDLE: 0,
    _frameworkState: 0,
    _browserShown: browserShown,
    _currTmpltInstance: {},
    _focusStack: [{ id: app }],
    getCurrentApp: () => app,
    getCurrCtxtId: () => ctxt,
    multicontroller: { getMode: () => "controllerActive" },
    common: {
      _isVehicleInMotion: !!opts.moving,
      _cachedVuiState: "Idle",
      handleControllerEvent: baseInput,
      getCommonTransitionData: baseTrans
    },
    sendEventToMmui: (target, ev) => {
      sentMmui.push([target, ev]);
      if (opts.reclaimSucceeds && (ev === "Global.IntentHome" || ev === "Global.GoBack")) {
        app = "system";
        ctxt = "HomeScreen";
        fw._browserShown = true;
        fw._focusStack = [{ id: "system" }];
      }
    },
    instantiateControl: (id, parent, kind, props) => {
      assert.strictEqual(kind, "Dialog3Ctrl");
      const btnKeys = props.buttonConfig ? Object.keys(props.buttonConfig) : [];
      const dlg = {
        props,
        focus: props.initialFocus || 0,
        destroyed: false,
        lastText2: props.text2 || "",
        setText2: (t) => { dlg.lastText2 = t; },
        divElt: { classList: { add() {} }, style: {} },
        handleControllerEvent: (ev) => {
          if (ev === "cw" || ev === "right") dlg.focus = (dlg.focus + 1) % Math.max(btnKeys.length, 1);
          else if (ev === "ccw" || ev === "left") dlg.focus = (dlg.focus + btnKeys.length - 1) % Math.max(btnKeys.length, 1);
          else if (ev === "select" && btnKeys[dlg.focus]) {
            props.defaultSelectCallback(dlg, props.buttonConfig[btnKeys[dlg.focus]].appData);
          }
        }
      };
      dialogs.push(dlg);
      activeDlg = dlg;
      return dlg;
    },
    destroyControl: (dlg) => {
      dlg.destroyed = true;
      if (activeDlg === dlg) activeDlg = null;
    }
  };

  let timers = [];
  let intervals = [];
  const win = {
    framework: fw,
    ocCarPlay: { cancel: () => { ocCancelled++; } },
    __mzdBootPromptCfg: {
      token: "abcdef0123456789abcdef0123456789",
      port: 15567,
      osName: opts.osName !== undefined ? opts.osName : "Greenlight 0.5.0",
      allowInstall: opts.allowInstall !== false,
      mode: opts.mode || "usb",
      resumeOp: opts.resumeOp || "install",
      installMode: opts.installMode || "default"
    },
    XMLHttpRequest: function () {
      this.open = (m, url) => { this.url = url; };
      this.abort = () => {};
      this.send = () => {
        requests.push(this.url);
        this.readyState = 4;
        const reply = opts.httpReply ? opts.httpReply(this.url) : { ok: true, alive: true };
        if (reply === null) {
          this.status = 0;
          this.responseText = "";
        } else {
          this.status = 200;
          this.responseText = JSON.stringify(reply);
        }
        if (this.onreadystatechange) this.onreadystatechange();
      };
    }
  };
  const doc = {
    body: {},
    querySelector: () => null,
    addEventListener: (k, fn) => { listeners[k] = fn; },
    removeEventListener: (k) => { delete listeners[k]; }
  };
  const ctx = vm.createContext({
    window: win,
    document: doc,
    Date,
    Number,
    String,
    Object,
    isFinite,
    JSON,
    setTimeout: (fn) => { timers.push(fn); return timers.length; },
    clearTimeout: () => {},
    setInterval: (fn) => { intervals.push(fn); return intervals.length; },
    clearInterval: () => { intervals = []; }
  });
  vm.runInContext(code, ctx);
  const pump = () => {
    const q = timers;
    timers = [];
    for (const fn of q) fn();
  };
  const tickPing = () => {
    for (const fn of intervals.slice()) fn();
  };
  return { win, fw, dialogs, sentMmui, requests, pump, tickPing, getOcCancelled: () => ocCancelled, getActive: () => activeDlg, baseInput };
}

// 1. Reverse camera (backupparking) active -> NEVER sends Global.IntentHome and NEVER opens dialog!
const rev = runScenario({ initialApp: "backupparking", initialCtxt: "Reverse", browserShown: false, reclaimSucceeds: true });
rev.pump();
assert.strictEqual(rev.sentMmui.length, 0);
assert.strictEqual(rev.dialogs.length, 0);

// 2. CarPlay foreground -> cancels ocCarPlay, dispatches Global.IntentHome, then opens 1-screen 3-button OEM Dialog3Ctrl!
// Clicking Install directly skips Stock's redundant Step-2 confirm and jumps straight to standalone mzd-boot!
const cp = runScenario({ initialApp: "carplay", initialCtxt: "CarPlayUI", browserShown: false, reclaimSucceeds: true, installMode: "mzd-boot-confirm" });
assert.strictEqual(cp.getOcCancelled(), 1);
assert.deepStrictEqual(cp.sentMmui[0], ["common", "Global.IntentHome"]);
cp.pump();
assert.strictEqual(cp.dialogs.length, 1);
assert.strictEqual(cp.dialogs[0].props.title, "Greenlight 0.5.0 on USB");
assert.strictEqual(cp.dialogs[0].props.initialFocus, 0);
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button1.label, "Cancel");
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button2.label, "Try");
assert.strictEqual(cp.dialogs[0].props.buttonConfig.button3.label, "Install");

// Commander knob: cw (Try) -> cw (Install) -> select -> directly dispatches a=install & shows "Starting installer..." (zero Step-2 confirm)!
cp.fw.common.handleControllerEvent("cw");
cp.fw.common.handleControllerEvent("cw");
cp.fw.common.handleControllerEvent("select");
assert.strictEqual(cp.getActive().props.contentStyle, "style27");
assert.strictEqual(cp.getActive().props.fullScreen, true);
assert.strictEqual(cp.getActive().props.text1, "Starting installer...");
assert.strictEqual(cp.getActive().props.text2, "Do not remove the USB drive.");
assert(cp.requests.some((u) => u.includes("/choose?t=abcdef0123456789abcdef0123456789&a=install&m=0")));

// 2b. Mode-A live-usb hook-only install still keeps 2-step confirm + goBack restore!
const lv = runScenario({ installMode: "live-usb" });
lv.fw.common.handleControllerEvent("cw");
lv.fw.common.handleControllerEvent("cw");
lv.fw.common.handleControllerEvent("select");
lv.pump();
assert.strictEqual(lv.dialogs.length, 2);
assert.strictEqual(lv.dialogs[1].props.title, "Install Greenlight 0.5.0?");
assert.strictEqual(lv.dialogs[1].props.initialFocus, 0);
lv.fw.common.handleControllerEvent("goBack");
lv.pump();
assert.strictEqual(lv.dialogs.length, 3);
assert.strictEqual(lv.dialogs[2].props.title, "Greenlight 0.5.0 on USB");

// 3. Commander goBack on 3-button prompt -> sends cancel & restores common.handleControllerEvent!
const can = runScenario({ initialApp: "androidauto", initialCtxt: "AndroidAutoUI", browserShown: false, reclaimSucceeds: true, osName: "<unnamed>" });
assert.deepStrictEqual(can.sentMmui[0], ["common", "Global.IntentHome"]);
can.pump();
assert.strictEqual(can.dialogs[0].props.title, "<unnamed> on USB");
can.fw.common.handleControllerEvent("goBack");
assert.strictEqual(can.fw.common.handleControllerEvent, can.baseInput);
assert(can.requests.some((u) => u.includes("&a=cancel&m=0")));

// 4. Moving refusal from backend -> releases blocking progress & shows OEM OK notice!
const mov = runScenario({
  moving: true,
  installMode: "mzd-boot-confirm",
  httpReply: () => ({ ok: false, title: "Vehicle must be parked", message: "Stop the car and shift into Park before installing." })
});
mov.fw.common.handleControllerEvent("cw");
mov.fw.common.handleControllerEvent("cw");
mov.fw.common.handleControllerEvent("select");
mov.pump();
assert.strictEqual(mov.getActive().props.title, "Vehicle must be parked");
assert.strictEqual(mov.getActive().props.buttonConfig.button1.label, "OK");

// 5 (P1-2): Latching rebooting:true prevents false error dialog when Stock init shuts down tcpsvd!
let pingStep = 0;
const reb = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "install" };
    pingStep++;
    if (pingStep === 1) return { ok: true, alive: true, rebooting: true };
    return null; // tcpsvd closed during reboot
  }
});
reb.fw.common.handleControllerEvent("cw");
reb.fw.common.handleControllerEvent("cw");
reb.fw.common.handleControllerEvent("select");
reb.tickPing(); // latches rebooting = true
reb.tickPing(); // disconnect ignored
reb.tickPing(); // disconnect ignored
reb.pump();
assert.strictEqual(reb.getActive().props.contentStyle, "style27");
assert.strictEqual(reb.getActive().props.text1, "Starting installer...");

// 6 (P2-4 + Bug #8c): Dead backend without rebooting:true shows error notice, repeated ping ticks NEVER flash it away, and OK closes cleanly!
const deadS = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => (url.includes("/choose") ? { ok: true, choice: "install" } : null)
});
deadS.fw.common.handleControllerEvent("cw");
deadS.fw.common.handleControllerEvent("cw");
deadS.fw.common.handleControllerEvent("select");
deadS.tickPing();
deadS.tickPing();
deadS.pump();
assert.strictEqual(deadS.getActive().props.title, "Action did not finish");
// Subsequent ping ticks while reading the error MUST NOT dismiss it!
deadS.tickPing();
deadS.tickPing();
deadS.pump();
assert.strictEqual(deadS.getActive().props.title, "Action did not finish");
deadS.fw.common.handleControllerEvent("select"); // OK -> cleanup("session_ended")
deadS.pump();
assert.strictEqual(deadS.getActive(), null);

// 6b (Bug #8c): Backend status=error surfaces clear title + message + code, resists early suspend/ping ticks, and closes on OK!
const errS = runScenario({
  installMode: "mzd-boot-confirm",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "try" };
    return {
      ok: true,
      alive: true,
      rebooting: false,
      status: "error",
      error: {
        code: "12",
        title: "Could not start Greenlight 0.5.0",
        message: "Boot attempts limit reached on USB stick."
      }
    };
  }
});
errS.fw.common.handleControllerEvent("cw"); // Try
errS.fw.common.handleControllerEvent("select");
errS.tickPing();
errS.pump();
assert.strictEqual(errS.getActive().props.title, "Could not start Greenlight 0.5.0");
assert(errS.getActive().props.text1.includes("Boot attempts limit reached on USB stick."));
assert(errS.getActive().props.text1.includes("(code 12)"));
// Repeated ping ticks and premature suspend before 5 s MUST keep the error readable!
errS.tickPing();
errS.tickPing();
errS.fw.common.getCommonTransitionData();
errS.pump();
assert.strictEqual(errS.getActive().props.title, "Could not start Greenlight 0.5.0");
errS.fw.common.handleControllerEvent("select"); // Explicit OK closes cleanly
errS.pump();
assert.strictEqual(errS.getActive(), null);

// 7 (MZD_RECOVERY Resume): ACC-shutoff guidance + live /ping progress.json updates setText2!
const pa = runScenario({
  mode: "resume",
  resumeOp: "install",
  httpReply: (url) => {
    if (url.includes("/choose")) return { ok: true, choice: "resume" };
    return {
      ok: true,
      alive: true,
      rebooting: false,
      progress: { phase: "Backing up Mazda system", pct: 42, eta: "About 2 min remaining", multiMinute: true }
    };
  }
});
pa.fw.common.handleControllerEvent("cw");
pa.fw.common.handleControllerEvent("select");
assert(pa.getActive().props.text2.includes("Press brake or open driver door every 5 mins."));
pa.tickPing();
assert(pa.getActive().lastText2.includes("Backing up Mazda system (42%) · About 2 min remaining"));

// 8 (MZD_RECOVERY Resume Uninstall): opens Cancel-default "Resume Uninstall?", Commander cw+select dispatches a=resume!
const resU = runScenario({ mode: "resume", resumeOp: "uninstall", osName: "Greenlight 0.4.0" });
assert.strictEqual(resU.dialogs[0].props.title, "Resume Uninstall?");
assert.strictEqual(resU.dialogs[0].props.initialFocus, 0);
assert.strictEqual(resU.dialogs[0].props.buttonConfig.button1.label, "Cancel");
assert.strictEqual(resU.dialogs[0].props.buttonConfig.button2.label, "Resume");
resU.fw.common.handleControllerEvent("cw");
resU.fw.common.handleControllerEvent("select");
assert.strictEqual(resU.getActive().props.contentStyle, "style27");
assert.strictEqual(resU.getActive().props.text1, "Uninstalling Greenlight 0.4.0...");
assert(resU.getActive().props.text2.includes("Press brake or open driver door every 5 mins."));
assert(resU.requests.some((u) => u.includes("&a=resume&m=0")));

// 9 (MZD_RECOVERY Resume Install): opens Cancel-default "Resume Install?" cleanly!
const resI = runScenario({ mode: "resume", resumeOp: "install", osName: "Greenlight 0.5.0" });
assert.strictEqual(resI.dialogs[0].props.title, "Resume Install?");
assert.strictEqual(resI.dialogs[0].props.initialFocus, 0);
resI.fw.common.handleControllerEvent("goBack");
assert(resI.requests.some((u) => u.includes("&a=cancel&m=0")));
NODE_EOF
    then
        pass "Phase 4 JS: Opera Dialog3Ctrl behavioral harness (Reverse guard, CarPlay/AA reclaim, Commander knob 2-step confirm, goBack restore & moving refusal) PASS"
    else
        fail "Phase 4 JS: Opera Dialog3Ctrl behavioral harness FAILED!"
    fi
fi

echo ""
echo "[9d] Direct Bone-Stock -> Pure-Stock-3.0.35 Stage 2 handoff (#37 + #38)"

S2D_USB="$TMP_ROOT/s2-direct-usb"
S2D_LOG="$TMP_ROOT/s2-direct-carrier.log"
S2D_FFX="$TMP_ROOT/s2-direct-ffx00.img"
S2D_FFX_NONSTOCK="$TMP_ROOT/s2-direct-ffx00-nonstock.img"
S2D_S0_GOOD="$TMP_ROOT/s2-direct-factory-s0.bin"
mkdir -p "$S2D_USB/boot"
printf 'FAKE_KO_BYTES_FOR_DIRECT_STAGE2\n' > "$S2D_USB/boot/oc_kexec_jump.ko"
printf 'FAKE_STAGE1_BIN\n' > "$S2D_USB/boot/mzd-stage1.bin"
printf '070701FAKE_STAGE2_OVERLAY\n' > "$S2D_USB/boot/stage2-overlay.cpio"
S2D_KO_SHA=$(shasum -a 256 "$S2D_USB/boot/oc_kexec_jump.ko" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/oc_kexec_jump.ko" | awk '{print $1}')
S2D_S1_SHA=$(shasum -a 256 "$S2D_USB/boot/mzd-stage1.bin" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/mzd-stage1.bin" | awk '{print $1}')
S2D_OV_SHA=$(shasum -a 256 "$S2D_USB/boot/stage2-overlay.cpio" 2>/dev/null | awk '{print $1}' || sha256sum "$S2D_USB/boot/stage2-overlay.cpio" | awk '{print $1}')
cat > "$S2D_USB/cmu-boot.toml" << EOF
schema = 1
name = "Greenlight"
version = "0.5.0"
kernel = "boot/zImage"
dtb = "boot/board.dtb"
initramfs = "boot/initramfs.cpio.zst"
kexec_module = "boot/oc_kexec_jump.ko"
stage1_bin = "boot/mzd-stage1.bin"
stage2_overlay = "boot/stage2-overlay.cpio"
cmdline = "mzd.direct_ibc=1"

[sha256]
kernel = "$(printf 'a%.0s' $(seq 1 64))"
dtb = "$(printf 'b%.0s' $(seq 1 64))"
initramfs = "$(printf 'c%.0s' $(seq 1 64))"
kexec_module = "${S2D_KO_SHA}"
stage1_bin = "${S2D_S1_SHA}"
stage2_overlay = "${S2D_OV_SHA}"
EOF

cat > "$S2D_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
printf '%s\n' "\$*" >> "$S2D_LOG"
exit 0
EOF
chmod 755 "$S2D_USB/mzd-carrier"

# Build synthetic 512 B Stock TOOB sector 0 (entry 0: type=0, esz=20, start=1, nsec=100) + non-Stock sector 0 (start=8208)
python3 - "$S2D_FFX" "$S2D_FFX_NONSTOCK" "$S2D_S0_GOOD" << 'PY_S2D'
import struct, sys
s0 = bytearray(512)
struct.pack_into("<II", s0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", s0, 0x40, 0, 20, 4096, 1, 100)
with open(sys.argv[3], "wb") as f:
    f.write(s0)
with open(sys.argv[1], "wb") as f:
    f.write(s0 + b"\x00" * 4096)

ns0 = bytearray(512)
struct.pack_into("<II", ns0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", ns0, 0x40, 0, 20, 4096, 8208, 100)
with open(sys.argv[2], "wb") as f:
    f.write(ns0 + b"\x00" * 4096)
PY_S2D

# 9d-1: Fresh Install on Two-Stage stick -> 1-hop `kexec-stock --via-kexec-module --stage2-overlay --initial-screen confirm-install`, ZERO MZD_RECOVERY USB writes!
: > "$S2D_LOG"
OUT_S2D_IN=$(
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_IN" "OEM_STAGE2_DIRECT_EXEC: mode=confirm-install" "Direct Stage 2 Install: routes straight to Stock 3.0.35 Stage 2 (zero Linux 7 hop)"
assert_contains "$OUT_S2D_IN" "OEM_PROMPT_DONE: action=install mode=stage2-direct status=ok writes=0" "Direct Stage 2 Install: completes with 0 car writes"
assert_contains "$S2D_CALL" "kexec-stock --ffx00-image " "Direct Stage 2 Install: invokes mzd-carrier kexec-stock"
assert_contains "$S2D_CALL" "--via-kexec-module " "Direct Stage 2 Install: passes RAM-staged oc_kexec_jump.ko"
assert_contains "$S2D_CALL" "--stage2-overlay " "Direct Stage 2 Install: passes RAM-staged stage2-overlay"
assert_contains "$S2D_CALL" "--expected-stage2-overlay-sha256 ${S2D_OV_SHA}" "Direct Stage 2 Install: pins stage2-overlay SHA-256"
assert_contains "$S2D_CALL" "--initial-screen confirm-install" "Direct Stage 2 Install: opens confirm-install directly"
assert_eq "$([ -d "$S2D_USB/MZD_RECOVERY" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Install: writes ZERO MZD_RECOVERY files to USB before user confirms!"

# 9d-2: Non-Stock /dev/ffx00 without factory Sector 0 backup fails closed (zero kexec)!
: > "$S2D_LOG"
S2D_NS_RC=0
OUT_S2D_NS=$(
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX_NONSTOCK" \
    MZD_OEM_BOOT1_TARGET="/nonexistent-boot1" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
) || S2D_NS_RC=$?
assert_eq "$([ "$S2D_NS_RC" -ne 0 ] && echo 1 || echo 0)" "1" "Direct Stage 2 Install: non-Stock ffx00 without factory Sector 0 fails closed"
assert_contains "$OUT_S2D_NS" "OEM_STAGE2_DIRECT_ABORT: missing_factory_sector0_for_non_stock_ffx00" "Direct Stage 2 Install: emits explicit missing_factory_sector0 abort"
assert_eq "$(wc -l < "$S2D_LOG" | tr -d ' \t\r\n')" "0" "Direct Stage 2 Install: fail-closed non-Stock never executes kexec"

# 9d-3: Resume Install & Resume Uninstall on Two-Stage stick (even WITHOUT loose option-a2-ffx00 on USB!) -> 1-hop direct Stage 2!
mkdir -p "$S2D_USB/MZD_RECOVERY"
cp -f "$S2D_S0_GOOD" "$S2D_USB/MZD_RECOVERY/ffx00-sector0.bin"
cat > "$S2D_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "uninstall_mbr_restored"
os_name = "Greenlight"
EOF
: > "$S2D_LOG"
OUT_S2D_RES_UN=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX_NONSTOCK" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_RES_UN_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_RES_UN" "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=ok" "Direct Stage 2 Resume Uninstall: succeeds without loose option-a2-ffx00 and splices factory Sector 0"
assert_contains "$S2D_RES_UN_CALL" "--stage2-action path-a-uninstall" "Direct Stage 2 Resume Uninstall: routes directly to PID-1 path-a-uninstall (zero Linux 7 hop)"
assert_eq "$([ -e "$S2D_USB/MZD_RECOVERY/pending-pid1.env" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Resume Uninstall: never writes legacy pending-pid1.env"

cat > "$S2D_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "install_p3_populated"
os_name = "Greenlight"
EOF
: > "$S2D_LOG"
OUT_S2D_RES_IN=$(
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_PID1_HANDOFF=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$S2D_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    sh "$OEM_SH" \
        --usb-dir "$S2D_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
S2D_RES_IN_CALL=$(cat "$S2D_LOG")
assert_contains "$OUT_S2D_RES_IN" "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=ok" "Direct Stage 2 Resume Install: routes straight to Stage 2 confirm-install"
assert_contains "$S2D_RES_IN_CALL" "--initial-screen confirm-install" "Direct Stage 2 Resume Install: passes --initial-screen confirm-install"
assert_eq "$([ -e "$S2D_USB/MZD_RECOVERY/pending-pid1.env" ] && echo 1 || echo 0)" "0" "Direct Stage 2 Resume Install: never writes legacy pending-pid1.env"
