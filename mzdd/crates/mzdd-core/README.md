# `mzdd-core`

Board-agnostic deterministic Layer-1 engine, normalized automotive subsystems, and binary
`/run/mzd/*` IPC server reactor shared 1:1 by `mzdd` (hardware), `mzd-vm` (virtual CMU
simulator), and direct-hardware `libmzd` consumers.

## Guarantees

- Zero board-specific device paths (`/dev/spidev*`, `/dev/ttymxc*`, `/sys/class/gpio`).
- Zero `serde` / `serde_json` dependencies (`mzd-protocol` + `libc` only).
- Deterministic, clock-injectable state machines for power/crank supervision, FMVSS 111
  Reverse DRM failover, audio routing, backlight curves, Bluetooth pairing, vehicle settings,
  and warning allowable/debounce gating.
