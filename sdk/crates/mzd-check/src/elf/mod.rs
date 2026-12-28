// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust ELF32 ARMv7 EABI5 / VFPv3-D16 / GLIBC VERNEED / libatomic / hardware-access checker.
//!
//! Zero external tools (`readelf` not required) — runs identically on macOS and Linux.

#![forbid(unsafe_code)]

mod parse;

use parse::{
    SHT_ARM_ATTRIBUTES, SHT_DYNAMIC, SHT_DYNSYM, SHT_GNU_VERNEED, SHT_SYMTAB,
    audit_banned_hardware_paths, audit_dynamic_section, audit_symtab_section,
    audit_verneed_section, check_elf_header, parse_arm_attributes, parse_sections,
    validate_arm_attributes,
};
use std::fmt;
use std::fs;
use std::path::Path;

/// Maximum permitted GLIBC version (`2.34.0` baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlibcVersion(pub u32, pub u32, pub u32);

impl fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.2 == 0 {
            write!(f, "{}.{}", self.0, self.1)
        } else {
            write!(f, "{}.{}.{}", self.0, self.1, self.2)
        }
    }
}

/// Options controlling static ARMv7 ELF auditing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfCheckOptions {
    pub max_glibc: GlibcVersion,
    /// When `true`, audit a Layer-1 daemon (`mzdd`, `mzd-persist`): still enforces ARMv7-A
    /// hard-float, `GLIBC <= max_glibc`, zero `libatomic`, zero X11, and zero-brick device bans
    /// (`/dev/spidev0`, `/dev/mtd`, `/dev/dri/card0`), while allowing Layer-1 VIP SPI / `boot1`.
    pub layer1_daemon: bool,
}

impl Default for ElfCheckOptions {
    fn default() -> Self {
        Self {
            max_glibc: GlibcVersion(2, 34, 0),
            layer1_daemon: false,
        }
    }
}

/// Single-source-of-truth specification for one static ARMv7 ELF check enforced by `mzd-check elf`.
///
/// Consumed by `xtask docs` to generate the ABI enforcement reference in `docs/BUILD_AN_OS.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfRuleDoc {
    pub rule: &'static str,
    pub requirement: &'static str,
    pub common_pitfall: &'static str,
}

/// Complete set of static ARMv7 ELF rules audited by [`check_elf_bytes_with_options`].
pub const ELF_CHECK_RULES: &[ElfRuleDoc] = &[
    ElfRuleDoc {
        rule: "ELF class & endianness",
        requirement: "`ELFCLASS32` + `ELFDATA2LSB` + `EM_ARM` (`40`), ARM `EABI5` (`0x05000000`), hard-float `EF_ARM_ABI_FLOAT_HARD` (`0x00000400`).",
        common_pitfall: "Passing a host x86_64/aarch64 binary or `arm-linux-gnueabi` soft-float binary instead of `armv7-unknown-linux-gnueabihf`.",
    },
    ElfRuleDoc {
        rule: "ARM EABI attributes",
        requirement: "`Tag_CPU_arch >= 10` (ARMv7), `Tag_CPU_name` ARMv7-A / Cortex-A9, `Tag_FP_arch` in `3..=8` (VFPv3/VFPv3-D16), `Tag_ABI_VFP_args == 1`.",
        common_pitfall: "Compiling with ARMv6/softfp flags or incompatible FPU targets instead of `armv7-unknown-linux-gnueabihf`.",
    },
    ElfRuleDoc {
        rule: "GLIBC symbol ceiling",
        requirement: "All `SHT_GNU_VERNEED` `GLIBC_*` entries must be `<= GLIBC_2.34` (default; overridable via `--max-glibc`).",
        common_pitfall: "Building on Debian Bookworm/Ubuntu 24.04 (`GLIBC_2.38+`) instead of `rust:1-bullseye` (GLIBC 2.31), or calling `f32::hypot` / `f64::hypot` on newer glibc (`hypotf@GLIBC_2.35`).",
    },
    ElfRuleDoc {
        rule: "Zero 64-bit `libatomic`",
        requirement: "Zero `DT_NEEDED` `libatomic.so*` and zero undefined `__atomic_*_8` symbols in `.dynsym`/`.symtab`.",
        common_pitfall: "Using `AtomicU64` / `AtomicI64` directly on 32-bit ARMv7 (use `AtomicU32` or a 32-bit seqlock instead).",
    },
    ElfRuleDoc {
        rule: "Zero X11 / XCB linkage",
        requirement: "Zero `DT_NEEDED` matching `libX11*`, `libxcb*`, `libXext*`, `libXcursor*`, `libXi*`, `libXrandr*`, `libXfixes*`, `libXrender*`, `libXau*`, `libXdmcp*`, `libXinerama*`, `libXxf86vm*`, `libXcomposite*`, or `libXdamage*`.",
        common_pitfall: "Pulling a desktop GUI toolkit (`winit`, `sdl2`, `egui` default features) without disabling X11 backends; render via `mzd-display` DRM/GBM/GLES2 instead.",
    },
    ElfRuleDoc {
        rule: "Banned raw hardware paths",
        requirement: "Layer-2 Guests must not embed raw `/dev/spidev*`, `/dev/mtd*`, `/dev/mmcblk*`, `/dev/ffx00`, `/dev/mem`, or hardcoded `/dev/dri/card0` literals (`--layer1` still forbids SPI-NOR bus 0 and `/dev/dri/card0`).",
        common_pitfall: "Hardcoding `/dev/dri/card0` (on i.MX6Q `etnaviv` probes `card0` and `imx-drm` binds `card1` — always use `mzd-display` or `$MZD_DRM_DEVICE`) or touching raw car buses instead of `/run/mzd/*`.",
    },
];

/// Detailed audit report for an ARMv7 guest ELF binary.
#[derive(Debug, Clone)]
pub struct ElfCheckReport {
    pub cpu_name: Option<String>,
    pub cpu_arch: Option<u64>,
    pub fp_arch: Option<u64>,
    pub abi_vfp_args: Option<u64>,
    pub max_glibc_found: Option<GlibcVersion>,
    pub needed_libs: Vec<String>,
    pub violations: Vec<String>,
}

impl ElfCheckReport {
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Audit a compiled guest ELF binary byte buffer against `mzd-kit` Mazda Connect Gen-1 ABI rules.
pub fn check_elf_bytes(bytes: &[u8], max_glibc: GlibcVersion) -> ElfCheckReport {
    check_elf_bytes_with_options(
        bytes,
        ElfCheckOptions {
            max_glibc,
            layer1_daemon: false,
        },
    )
}

/// Audit a compiled ARMv7 ELF binary byte buffer with explicit [`ElfCheckOptions`].
pub fn check_elf_bytes_with_options(bytes: &[u8], opts: ElfCheckOptions) -> ElfCheckReport {
    let mut report = ElfCheckReport {
        cpu_name: None,
        cpu_arch: None,
        fp_arch: None,
        abi_vfp_args: None,
        max_glibc_found: None,
        needed_libs: Vec::new(),
        violations: Vec::new(),
    };

    if !check_elf_header(bytes, &mut report) {
        return report;
    }

    let sections = parse_sections(bytes);
    for sec in &sections {
        let Some(sec_bytes) = bytes.get(sec.sh_offset..sec.sh_offset.saturating_add(sec.sh_size))
        else {
            continue;
        };

        if sec.sh_type == SHT_ARM_ATTRIBUTES {
            parse_arm_attributes(sec_bytes, &mut report);
        }

        let linked_strtab = sections
            .get(sec.sh_link)
            .and_then(|s| bytes.get(s.sh_offset..s.sh_offset.saturating_add(s.sh_size)));

        if let Some(strtab) = linked_strtab {
            match sec.sh_type {
                SHT_DYNAMIC => audit_dynamic_section(sec_bytes, strtab, &mut report),
                SHT_GNU_VERNEED => {
                    audit_verneed_section(sec_bytes, strtab, opts.max_glibc, &mut report);
                }
                SHT_DYNSYM | SHT_SYMTAB => {
                    audit_symtab_section(sec_bytes, strtab, sec.sh_entsize, &mut report);
                }
                _ => {}
            }
        }
    }

    validate_arm_attributes(&mut report);
    audit_banned_hardware_paths(bytes, opts.layer1_daemon, &mut report);

    report
}

/// Audit a guest ELF file on disk (rejects symlinks fail-closed).
pub fn check_elf_file(path: &Path, max_glibc: GlibcVersion) -> Result<ElfCheckReport, String> {
    check_elf_file_with_options(
        path,
        ElfCheckOptions {
            max_glibc,
            layer1_daemon: false,
        },
    )
}

/// Audit an ARMv7 ELF file on disk with explicit [`ElfCheckOptions`] (rejects symlinks fail-closed).
pub fn check_elf_file_with_options(
    path: &Path,
    opts: ElfCheckOptions,
) -> Result<ElfCheckReport, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "ELF target must be a regular non-symlink file: {}",
            path.display()
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(check_elf_bytes_with_options(&bytes, opts))
}
