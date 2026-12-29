# `mzd-vm`

One-command virtual **Gen-1 Mazda Connect** CMU runner with built-in `PROTOCOL_V1` simulator, zero-X11 native graphical window (`--gui`: macOS Cocoa, Linux Wayland-only, Windows Win32), headless PNG screenshots (`--screenshot-on-end`, `mzd-vm screenshot`), scripted event injection (`--script`), and optional Cortex-A9 Docker cgroups isolation (`--docker`).

## Install

```bash
# With native graphical 800x480 simulator (default)
cargo install mzd-vm

# Headless-only (zero GUI dependencies: ideal for CI / SSH)
cargo install mzd-vm --no-default-features

# Or install directly from a local mzd-kit checkout:
cargo install --path sdk/crates/mzd-vm
```

## Quickstart

```bash
# Run a Guest interactively in the native 800x480 virtual CMU window (pass --bose off for Standard amp trim)
mzd-vm run --gui -- cargo run --bin <your-guest>
mzd-vm run --gui --bose off -- cargo run --bin <your-guest>

# Persist $MZD_GUEST_DIR across simulator runs (defaults to <run-dir>/guest-data unless --data-dir is passed)
mzd-vm run --gui --data-dir ./guest-data -- cargo run --bin <your-guest>

# Headless scripted verification + PNG screenshot (works on CI & SSH)
# Use --exit-after-script so mzd-vm captures --screenshot-on-end BEFORE stopping the Guest!
mzd-vm run --script scenario.txt --exit-after-script --screenshot-on-end out.png -- cargo run --bin <your-guest>

# Run live PROTOCOL_V1 conformance checks against the built-in simulator
mzd-vm run -- mzd-check live --test-sim-interlocks
```

`--script` supports interactive inputs (`dial`, `button`, `touch`), vehicle & trim events (`reverse`, `camera`, `night`, `tuner`, `vehicle`, `bose`, `battery`, `acc`, `door-wake`, `time`), extended telemetry (`powertrain`, mergeable `eco`/`energy-economy`, `maintenance`), Bluetooth pairing (`bt-ssp`, `bt-device`), and synchronization (`wait-ready`, `sleep`, `screenshot`).

## Camera mode preference

Opt in with `GUEST_CAP_CAMERA_MODE`, then use `HalCommand::SetCameraMode` and `HalEvent::CameraMode` as described in the [camera HAL contract](../../../docs/PROTOCOL_V1.md#75-optional-camera-capture-mode). The simulator keeps hardware preferences in `.mzd-vm-hw-prefs.cfg` under `--data-dir`. Reuse that directory on the next launch to observe the new boot preference. The actual capture mode stays unknown because the VM publishes a synthetic image. The setting does not affect its cadence.

## Optional parking camera profiles

Set `MZD_VM_CAMERA_PREVIEW=1` on the built-in simulator to publish synthetic camera frames through the existing `camera.shm` RGB565 ring. Choose **Rear only** or **360°** in **Vehicle → Camera**, or press **C**. The simulator updates the advertised equipment and image together, including while Reverse is active. The initial six sonar levels are `2,4,2,0,0,0`. Changing camera equipment preserves sonar readings and the camera signal setting.

Set `MZD_VM_CAMERA_PROFILE=rear` for one camera that activates only in Reverse. A rear-only car rejects camera view selection. The default `MZD_VM_CAMERA_PROFILE=360` supports the five layouts below. Guests need the extended telemetry subscription and their own display policy. The default L1 failover screen continues to show the regular test card.

The desktop fixture models an automatic transmission. **V** toggles the remembered forward layout. **R** toggles Reverse. **D** selects Drive and **P** selects Park. **K** cycles 0, 5 and 15 km/h in Drive. Commander push is separate from the dash VIEW switch. The VM sets camera demand for an active parking view independently of Reverse.

| Environment option | Default | Effect when enabled |
|---|---|---|
| `MZD_VM_CAMERA_STARTUP` | 0 | Start on top/front and reopen on entering Run |
| `MZD_VM_CAMERA_AFTER_REVERSE` | 1 | Show top/front on R → Drive or Low below 15 km/h |
| `MZD_VM_CAMERA_OBSTACLES` | 1 | Open on a new, active, error-free sonar display request in forward gear below 15 km/h with the parking brake released |

Use 0 or 1 for each option. The [Gen 1 operating rules](https://www.mazdausa.com/static/manuals/2018/mazda6/contents/05283003.html) allow 270 seconds below 15 km/h and cancel on reaching the threshold. A manual activation at or above the threshold allows eight seconds. If the vehicle has slowed by then, the rest of the original 270 seconds remains available. Cycling layouts preserves the deadline. The module cancels on shifting into Park or leaving Run. Opening VIEW while already in Park is allowed.

The simulator procedurally renders the front, rear, overhead, and side-mirror parking scenes into RGB565 frames at startup with zero binary assets or disk I/O. The Guest adds its own navigation, guides and sensor indications. These scenes convey no measured distances or vehicle calibration.

```bash
# Set GUEST_BIN to the local path of a compatible display Guest
MZD_VM_CAMERA_PREVIEW=1 mzd-vm run --gui --run-dir ./preview -- "$GUEST_BIN"

# From a second terminal, with the same run directory
mzd-vm inject --run-dir ./preview parking --view-sys 1 --cam-view 4
mzd-vm inject --run-dir ./preview parking --view-sys 1 --cam-view 5
mzd-vm inject --run-dir ./preview reverse on
mzd-vm inject --run-dir ./preview parking --view-sys 1 --cam-view 2
mzd-vm inject --run-dir ./preview reverse off
```

These view values apply only to the 360° simulator profile. Real Mazda status bytes and view selection remain unverified.

In the opt-in preview, a request for a forward layout or dismissal in Reverse returns `BlockedByInterlock`. Rear selections require Reverse. A rear-only profile rejects view requests as `Unsupported`. An unrecognized view command returns `InvalidValue`. Combined sonar and view telemetry can contain opaque system states, which remain available for replay without selecting a forward picture.

| Simulated state | `--view-sys` | `--cam-view` | Camera image |
|---|---|---|---|
| Ignition Run, outside Reverse | 1 | 3 / 4 / 5 | Top/front, front-wide or side clearance |
| Reverse | 1 | 1 / 2 | Top/rear or rear-wide |
| Outside Reverse | 0 | 0 | Dismissed |

Reverse entry forces top/rear. During Reverse, a front, unknown or missing selection falls back to top/rear. To simulate R → D, select Drive before engaging Reverse or stage the destination with `vehicle 0 0 drive brake_off` before `reverse off`. Signal loss suppresses all five images. Send both view fields together, since the simulator merges snapshots by source group.

Use `parking --active on --disp-req on --zones 1,3,7,0,0,0` for an obstacle request. Send `--disp-req off` before another request. Use `safety --rcta-left on` or `safety --rcta-right on` for rear cross-traffic indications. Use `capabilities --lhd off` to swap the two split panes without mirroring the images. In preview mode, reset commands for these three event groups send empty snapshots to subscribed Guests.

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md) for the compiler-synced `--script` DSL reference and full Guest developer workflow.
