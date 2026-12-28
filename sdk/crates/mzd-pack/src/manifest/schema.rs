// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-source-of-truth schema metadata for `mzd-guest.toml` (consumed by `xtask docs`).

/// Single-source-of-truth schema entry for one supported key in `mzd-guest.toml`.
///
/// Consumed by `xtask docs` to generate the `mzd-guest.toml` schema reference in
/// `docs/BUILD_AN_OS.md` without manual drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestTomlFieldDoc {
    pub section: &'static str,
    pub key: &'static str,
    pub ty: &'static str,
    pub required: bool,
    pub description: &'static str,
}

/// Complete declarative schema of `mzd-guest.toml` (`schema = 1` / `[runtime] protocol_version = 1`).
pub const GUEST_TOML_SCHEMA: &[GuestTomlFieldDoc] = &[
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "schema",
        ty: "u32",
        required: false,
        description: "Manifest schema version (`1`); required unless `[runtime] protocol_version = 1` is set.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "id",
        ty: "string",
        required: true,
        description: "Unique slug (`[a-z0-9][a-z0-9_-]*`, 1..=42 chars, non-FAT32-reserved); scopes persistent vault & asset directory.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "name",
        ty: "string",
        required: true,
        description: "Human-readable OS display name (1..=80 chars, shown in USB install/boot UI).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "version",
        ty: "string",
        required: false,
        description: "Optional Guest release version string (1..=32 non-whitespace ASCII chars).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "license",
        ty: "string",
        required: false,
        description: "Optional SPDX license identifier (1..=64 printable chars).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "board",
        ty: "string",
        required: false,
        description: "Target board ID: `mazda-gen1` (default) or `mazda-gen1-imx6q`.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "entrypoint",
        ty: "path",
        required: true,
        description: "Target executable path inside the Guest image (e.g. `/usr/bin/my-os`).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "binary",
        ty: "rel-path",
        required: false,
        description: "Host-relative path to the compiled ARMv7 ELF binary (e.g. `target/armv7-unknown-linux-gnueabihf/release/my-os`).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "rootfs",
        ty: "rel-path",
        required: false,
        description: "Optional host-relative directory tree overlaid onto the Guest rootfs (alternative to single binary).",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "args",
        ty: "string[]",
        required: false,
        description: "Optional command-line arguments passed verbatim to `entrypoint` on boot.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "assets",
        ty: "rel-path[]",
        required: false,
        description: "Optional host-relative asset files/directories staged under `/usr/share/mzd/guest/<id>/`.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "install_tips",
        ty: "string[]",
        required: false,
        description: "Up to 8 printable-ASCII tips (<= 72 B each) rotated in the first-time USB installer footer.",
    },
    GuestTomlFieldDoc {
        section: "[guest]",
        key: "cmdline_extra",
        ty: "string",
        required: false,
        description: "Optional allowlisted extra kernel cmdline tokens (validated fail-closed by `mzd-pack`).",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "protocol_version",
        ty: "u32",
        required: false,
        description: "Wire protocol major version (`1`); satisfies schema check if `[guest] schema` is omitted.",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "healthy_timeout_ms",
        ty: "u32",
        required: false,
        description: "Watchdog startup deadline (`100..=60000` ms) before Layer 1 assumes Guest failed to start.",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "quiesce_budget_ms",
        ty: "u32",
        required: false,
        description: "ACC-OFF clean-shutdown window (`1..=410` ms, bounded by Mazda VIP power-cut ceiling).",
    },
    GuestTomlFieldDoc {
        section: "[runtime]",
        key: "mzdd",
        ty: "bool",
        required: false,
        description: "Launch Layer-1 `mzdd` supervisor at boot (`true` default; `false` disables `mzdd` for direct hardware OSes).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "width",
        ty: "u16",
        required: false,
        description: "Declared panel width (`1..=4096`; Mazda Gen-1 native `800`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "height",
        ty: "u16",
        required: false,
        description: "Declared panel height (`1..=4096`; Mazda Gen-1 native `480`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "refresh_hz",
        ty: "u16",
        required: false,
        description: "Declared panel refresh rate (`1..=120`; Mazda Gen-1 native `60`).",
    },
    GuestTomlFieldDoc {
        section: "[display]",
        key: "drm_required",
        ty: "bool",
        required: false,
        description: "Whether the Guest renders via DRM/KMS (`true` for GUI Guests, `false` for headless services).",
    },
    GuestTomlFieldDoc {
        section: "[storage]",
        key: "quota_mib",
        ty: "u32",
        required: false,
        description: "Requested persistent storage quota (`1..=512` MiB) under `$MZD_GUEST_DIR`.",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "id",
        ty: "string",
        required: true,
        description: "Sidecar layer identifier (e.g. `cprxd`); must be pinned in `mzd-kit.lock` unless `optional = true`.",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "path",
        ty: "rel-path",
        required: false,
        description: "Optional host-relative path to the layer `.tar.zst` archive (overridden by `--layer <id>=<PATH>`).",
    },
    GuestTomlFieldDoc {
        section: "[[layers]]",
        key: "optional",
        ty: "bool",
        required: false,
        description: "If `true`, packing succeeds when the layer is absent from `mzd-kit.lock` (default `false`).",
    },
];
