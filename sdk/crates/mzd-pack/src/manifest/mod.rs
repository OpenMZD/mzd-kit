// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parsers for `mzd-guest.toml` and `mzd-kit.lock`.

#![forbid(unsafe_code)]

mod parse_guest;
mod parse_lock;
mod schema;
mod validate;

pub use parse_guest::{parse_guest_manifest, parse_guest_manifest_with_options};
pub use parse_lock::parse_kit_lock;
pub use schema::{GUEST_TOML_SCHEMA, GuestTomlFieldDoc};
pub use validate::{
    validate_cmdline_extra, validate_entrypoint_path, validate_guest_id, validate_rel_path,
};

use mzd_boot_kexec::sha256::Digest;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Supported schema version for `mzd-guest.toml` and `mzd-kit.lock`.
pub const SUPPORTED_SCHEMA: u32 = 1;
/// Maximum allowed TOML manifest file size (64 KiB).
pub const MAX_TOML_BYTES: u64 = 64 * 1024;
/// Maximum guest identifier length (`guest-<id>` fits in 48-byte `mzd-persist` vault limit).
pub const MAX_GUEST_ID_LEN: usize = 42;
/// Maximum number of OS-sourced first-time install tips in `mzd-guest.toml` (`install_tips`).
pub const MAX_INSTALL_TIPS: usize = 8;
/// Maximum byte length of each printable-ASCII install tip (fits `INTER_REG_22` 736 px footer).
pub const MAX_INSTALL_TIP_BYTES: usize = 72;

/// Manifest parsing or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackManifestError(pub String);

impl fmt::Display for PackManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PackManifestError {}

/// Declarative sidecar layer requested in `mzd-guest.toml` (`[[layers]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLayerSpec {
    pub id: String,
    pub path: Option<PathBuf>,
    pub optional: bool,
}

/// Declarative `mzd-guest.toml` guest application manifest (supports both canonical sectioned
/// `[guest]`/`[runtime]`/`[display]`/`[storage]`/`[[layers]]` v1 manifests and flat v1 manifests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestManifest {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub board: String,
    pub entrypoint: PathBuf,
    pub binary: Option<PathBuf>,
    pub rootfs: Option<PathBuf>,
    pub args: Vec<String>,
    pub assets: Vec<PathBuf>,
    pub install_tips: Vec<String>,
    pub layers: Vec<GuestLayerSpec>,
    pub cmdline_extra: Option<String>,
    pub healthy_timeout_ms: Option<u32>,
    pub quiesce_budget_ms: Option<u32>,
    /// Whether optional Layer-1 `mzdd` is launched at boot (`[runtime] mzdd = true|false`, default `true`).
    /// Setting `false` stages `/etc/mzd/mzdd-disabled` so `/init` skips `/bin/mzdd` and the Guest OS
    /// drives Mazda hardware directly (e.g. via the `libmzd` boundary over `mzd-hal-mazda-gen1` / `mzdd-core`).
    pub mzdd_enabled: bool,
    pub display_width: Option<u16>,
    pub display_height: Option<u16>,
    pub display_refresh_hz: Option<u16>,
    pub drm_required: Option<bool>,
    pub storage_quota_mib: Option<u32>,
}

/// Which configuration source selected the resolved Guest host binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryResolutionSource {
    /// Explicit CLI `--binary <PATH>` override.
    CliOverride,
    /// Explicit `[guest] binary = "..."` path in `mzd-guest.toml`.
    ManifestBinary,
    /// Entrypoint found inside `[guest] rootfs`.
    GuestRootfs,
    /// Flat binary staged next to `mzd-guest.toml` (derived from `[guest] entrypoint`).
    ManifestDirStaged,
}

/// Resolved host binary path plus target execution context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGuestBinary {
    pub host_path: PathBuf,
    pub rootfs_exec_target: Option<String>,
    pub source: BinaryResolutionSource,
    pub tried_paths: Vec<PathBuf>,
}

/// Actionable error returned when the compiled Guest binary cannot be located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryResolutionError(Box<BinaryResolutionDetail>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct BinaryResolutionDetail {
    guest_id: String,
    entrypoint: PathBuf,
    source_label: &'static str,
    tried_paths: Vec<PathBuf>,
    suggested_bin_name: String,
    expected_staged_path: PathBuf,
    cli_override_used: bool,
    manifest_binary_used: bool,
}

impl BinaryResolutionError {
    /// Exact candidate paths attempted during binary resolution.
    pub fn tried_paths(&self) -> &[PathBuf] {
        &self.0.tried_paths
    }
}

impl fmt::Display for BinaryResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = &self.0;
        writeln!(
            f,
            "guest binary for `{}` (entrypoint `{}`) not found via {}.",
            d.guest_id,
            d.entrypoint.display(),
            d.source_label
        )?;
        writeln!(f, "  Tried:")?;
        for p in &d.tried_paths {
            writeln!(f, "    - {}", p.display())?;
        }
        let target_example = format!(
            "target/armv7-unknown-linux-gnueabihf/release/{}",
            d.suggested_bin_name
        );
        if d.cli_override_used {
            write!(
                f,
                "  How to fix:\n    1. Build the ARMv7 binary first (see `docs/BUILD_AN_OS.md` §3 for the `rust:1-bullseye` Docker one-liner)\n    2. Verify the path passed to `--binary <PATH>`"
            )
        } else if d.manifest_binary_used {
            write!(
                f,
                "  How to fix:\n    1. Build the ARMv7 binary first (see `docs/BUILD_AN_OS.md` §3 for the `rust:1-bullseye` Docker one-liner)\n    2. Update `[guest] binary` in `mzd-guest.toml`, or override with `--binary <PATH>`"
            )
        } else {
            write!(
                f,
                "  How to fix (pick one):\n    1. Pass `--binary {target_example}` to `mzd-check package` / `mzd-pack pack`\n    2. Add `binary = \"{target_example}\"` under `[guest]` in `mzd-guest.toml`\n    3. Stage the compiled ARMv7 binary at `{}`",
                d.expected_staged_path.display()
            )
        }
    }
}

impl std::error::Error for BinaryResolutionError {}

fn normalize_guest_root(guest_root: &Path) -> &Path {
    if guest_root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        guest_root
    }
}

impl GuestManifest {
    /// Resolve `entrypoint` strictly inside `guest_root` (stripping target `/usr/bin/` or `/bin/`
    /// install prefix so host paths never escape `guest_root`).
    pub fn host_entrypoint_path(&self, guest_root: &Path) -> PathBuf {
        let root = normalize_guest_root(guest_root);
        let rel = self
            .entrypoint
            .strip_prefix("/usr/bin")
            .or_else(|_| self.entrypoint.strip_prefix("/bin"))
            .unwrap_or(&self.entrypoint);
        root.join(rel)
    }

    fn suggested_bin_name(&self) -> String {
        self.entrypoint
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.id)
            .to_string()
    }

    /// Resolve the host binary path with explicit precedence and actionable diagnostics:
    ///
    /// 1. CLI `--binary <PATH>` (`binary_override`)
    /// 2. `[guest] binary = "<rel>"` in `mzd-guest.toml` (resolved relative to `guest_root`)
    /// 3. `<guest_root>/<rootfs>/<entrypoint>` (when `[guest] rootfs` is set)
    /// 4. `<guest_root>/<entrypoint basename>` (`host_entrypoint_path`)
    ///
    /// Fails closed when an explicit `--binary` or `[guest] binary` does not exist (never silently
    /// falls back to a stale staged file), listing every exact path tried and how to fix it.
    pub fn resolve_binary(
        &self,
        guest_root: &Path,
        binary_override: Option<&Path>,
    ) -> Result<ResolvedGuestBinary, BinaryResolutionError> {
        let root = normalize_guest_root(guest_root);
        let expected_staged_path = self.host_entrypoint_path(root);
        let suggested_bin_name = self.suggested_bin_name();

        if let Some(cli_bin) = binary_override {
            let cand = cli_bin.to_path_buf();
            match fs::symlink_metadata(&cand) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                        guest_id: self.id.clone(),
                        entrypoint: self.entrypoint.clone(),
                        source_label: "CLI `--binary` override",
                        tried_paths: vec![cand],
                        suggested_bin_name,
                        expected_staged_path,
                        cli_override_used: true,
                        manifest_binary_used: false,
                    })));
                }
                _ => {
                    return Ok(ResolvedGuestBinary {
                        host_path: cand.clone(),
                        rootfs_exec_target: None,
                        source: BinaryResolutionSource::CliOverride,
                        tried_paths: vec![cand],
                    });
                }
            }
        }

        if let Some(ref bin_rel) = self.binary {
            let cand = root.join(bin_rel);
            match fs::symlink_metadata(&cand) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                        guest_id: self.id.clone(),
                        entrypoint: self.entrypoint.clone(),
                        source_label: "`[guest] binary` in `mzd-guest.toml`",
                        tried_paths: vec![cand],
                        suggested_bin_name,
                        expected_staged_path,
                        cli_override_used: false,
                        manifest_binary_used: true,
                    })));
                }
                _ => {
                    return Ok(ResolvedGuestBinary {
                        host_path: cand.clone(),
                        rootfs_exec_target: None,
                        source: BinaryResolutionSource::ManifestBinary,
                        tried_paths: vec![cand],
                    });
                }
            }
        }

        let mut tried_paths = Vec::with_capacity(2);
        if let Some(ref rf) = self.rootfs {
            let target_rel = self
                .entrypoint
                .strip_prefix("/")
                .unwrap_or(&self.entrypoint);
            let in_rootfs = root.join(rf).join(target_rel);
            tried_paths.push(in_rootfs.clone());
            match fs::symlink_metadata(&in_rootfs) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                _ => {
                    let abs = format!("/{}", target_rel.to_string_lossy());
                    return Ok(ResolvedGuestBinary {
                        host_path: in_rootfs,
                        rootfs_exec_target: Some(abs),
                        source: BinaryResolutionSource::GuestRootfs,
                        tried_paths,
                    });
                }
            }
        }

        tried_paths.push(expected_staged_path.clone());
        match fs::symlink_metadata(&expected_staged_path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Err(BinaryResolutionError(Box::new(BinaryResolutionDetail {
                    guest_id: self.id.clone(),
                    entrypoint: self.entrypoint.clone(),
                    source_label: "default staging lookup (neither `--binary` nor `[guest] binary` was set)",
                    tried_paths,
                    suggested_bin_name,
                    expected_staged_path,
                    cli_override_used: false,
                    manifest_binary_used: false,
                })))
            }
            _ => Ok(ResolvedGuestBinary {
                host_path: expected_staged_path,
                rootfs_exec_target: None,
                source: BinaryResolutionSource::ManifestDirStaged,
                tried_paths,
            }),
        }
    }

    /// Resolve the host binary path and optional target rootfs path without failing on missing files.
    ///
    /// Honors `[guest] binary` first, then `<guest_root>/<rootfs>/<target_rel>` when present,
    /// otherwise falls back to `host_entrypoint_path(guest_root)`.
    pub fn resolve_entrypoint_source(&self, guest_root: &Path) -> (PathBuf, Option<String>) {
        let root = normalize_guest_root(guest_root);
        if let Some(ref bin_rel) = self.binary {
            return (root.join(bin_rel), None);
        }
        if let Some(ref rf) = self.rootfs {
            let target_rel = self
                .entrypoint
                .strip_prefix("/")
                .unwrap_or(&self.entrypoint);
            let in_rootfs = root.join(rf).join(target_rel);
            if in_rootfs.exists() {
                let abs = format!("/{}", target_rel.to_string_lossy());
                return (in_rootfs, Some(abs));
            }
        }
        (self.host_entrypoint_path(root), None)
    }
}

/// Pinned optional sidecar layer entry inside `mzd-kit.lock` (`[[layers]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedLayer {
    pub id: String,
    pub bundle: PathBuf,
    pub sha256: Digest,
}

/// Pinned `mzd-kit.lock` base-image and sidecar-layer lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitLock {
    pub schema: u32,
    pub kit_version: String,
    pub profile: String,
    pub base_bundle: PathBuf,
    pub base_sha256: Digest,
    pub layers: Vec<LockedLayer>,
}

/// Format a deterministic `mzd-kit.lock` document.
pub fn format_kit_lock(lock: &KitLock) -> String {
    let mut out = format!(
        "schema = {}\nkit_version = \"{}\"\nprofile = \"{}\"\nbase_bundle = \"{}\"\nbase_sha256 = \"{}\"\n",
        lock.schema,
        lock.kit_version,
        lock.profile,
        lock.base_bundle.display(),
        lock.base_sha256.to_hex()
    );
    let mut sorted_layers: Vec<&LockedLayer> = lock.layers.iter().collect();
    sorted_layers.sort_by(|a, b| a.id.cmp(&b.id));
    for layer in sorted_layers {
        out.push_str(&format!(
            "\n[[layers]]\nid = \"{}\"\nbundle = \"{}\"\nsha256 = \"{}\"\n",
            layer.id,
            layer.bundle.display(),
            layer.sha256.to_hex()
        ));
    }
    out
}
