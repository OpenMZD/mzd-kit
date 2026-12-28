// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock Mazda Connect `3.0.35` kernel module path resolution, `mkfs.ext4` argument construction,
//! alternate-root symlink resolution, and 32-bit ELF `PT_INTERP` parsing.

use crate::OptionA2Error;
use std::path::{Path, PathBuf};

/// Relative paths of Stock Mazda Connect's FlashFX block modules in exact dependency order:
/// `ffxos.ko` (`depends=`) -> `flashfx.ko` (`depends=ffxos`) -> `ffxblk.ko` (`depends=flashfx`).
pub const FLASHFX_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/datalight/ffxos/ffxos.ko",
    "kernel/datalight/flashfx/flashfx.ko",
    "kernel/datalight/ffxblk/ffxblk.ko",
];

/// Relative paths of Stock Mazda Connect's `relfs` modules (already shipped inside Stock's
/// `type=1` initrd) used read-only to load the user's own `spidev.ko` from `/dev/ffx01p1`:
/// `relos.ko` -> `reliance.ko` -> `relfs.ko`.
pub const RELFS_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/datalight/relos/relos.ko",
    "kernel/datalight/reliance/reliance.ko",
    "kernel/datalight/relfs/relfs.ko",
];

/// Relative path of `spidev.ko` inside the user's Stock rootfs `/lib/modules/<release>/`.
pub const SPIDEV_MODULE_REL_PATH: &str = "kernel/drivers/spi/spidev.ko";

/// Relative paths of Stock Mazda Connect's eMMC/SDHCI modules in exact `modules.dep`
/// dependency order: `mmc_core.ko` -> `sdhci.ko` -> `sdhci-platform.ko` -> `mmc_block.ko`.
/// Stock 3.0.35 builds eMMC as loadable modules on RO `/dev/ffx01p1` (NOT built into zImage).
pub const MMC_MODULE_REL_PATHS: [&str; 4] = [
    "kernel/drivers/mmc/core/mmc_core.ko",
    "kernel/drivers/mmc/host/sdhci.ko",
    "kernel/drivers/mmc/host/sdhci-platform.ko",
    "kernel/drivers/mmc/card/mmc_block.ko",
];

/// Relative paths of Stock Mazda Connect's `ext4` modules in exact dependency order (P0-3):
/// `mbcache.ko` -> `jbd2/jbd2.ko` -> `ext4/ext4.ko` (Stock 3.0.35 ships ext4 as modules).
pub const EXT4_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/fs/mbcache.ko",
    "kernel/fs/jbd2/jbd2.ko",
    "kernel/fs/ext4/ext4.ko",
];

/// Optional Stock `vfat` + NLS modules (best-effort; skipped cleanly if built into zImage).
pub const VFAT_OPTIONAL_MODULE_REL_PATHS: [&str; 4] = [
    "kernel/fs/nls/nls_cp437.ko",
    "kernel/fs/nls/nls_iso8859-1.ko",
    "kernel/fs/fat/fat.ko",
    "kernel/fs/fat/vfat.ko",
];

/// Optional Stock USB mass-storage modules (best-effort; skipped cleanly if built into zImage).
pub const USB_STORAGE_OPTIONAL_MODULE_REL_PATHS: [&str; 5] = [
    "kernel/drivers/scsi/scsi_mod.ko",
    "kernel/drivers/scsi/sd_mod.ko",
    "kernel/drivers/usb/core/usbcore.ko",
    "kernel/drivers/usb/host/ehci-hcd.ko",
    "kernel/drivers/usb/storage/usb-storage.ko",
];

/// Build fail-closed `mkfs.ext4` argument list for Path A `/dev/mmcblk0p3` or Two-Stage
/// `/dev/mmcblk0p4`.
///
/// Disables `huge_file` (`-O ^huge_file`) because Stock Mazda Connect Linux `3.0.35` is compiled
/// with `CONFIG_LBDAF=n` and rejects RW mounts of default `/etc/mke2fs.conf` `huge_file` ext4
/// filesystems with `EINVAL` (`Filesystem with huge files cannot be mounted RDWR without CONFIG_LBDAF`).
/// On `/dev/mmcblk0p4` (~2 GiB writable OS/persist sandbox), trims the ext4 JBD2 journal to 4 MiB
/// (`-J size=4`, instead of default 32–64 MiB) so post-power-cut journal replay finishes in < 100 ms!
pub fn build_mkfs_ext4_args(dev: &str) -> Result<Vec<String>, OptionA2Error> {
    let (label, small_journal) = match dev {
        "/dev/mmcblk0p3" => ("MZD_BOOT", false),
        "/dev/mmcblk0p4" => ("MZD_OS", true),
        _ => {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing mkfs.ext4 target outside /dev/mmcblk0p3 or /dev/mmcblk0p4 (got {dev})"
            )));
        }
    };
    let mut args = vec![
        "-t".to_string(),
        "ext4".to_string(),
        "-O".to_string(),
        "^huge_file".to_string(),
    ];
    if small_journal {
        args.push("-J".to_string());
        args.push("size=4".to_string());
    }
    args.push("-F".to_string());
    args.push("-L".to_string());
    args.push(label.to_string());
    args.push(dev.to_string());
    Ok(args)
}

/// Resolve `target_path` inside an alternate root directory `root` (such as RO `/newroot`
/// mounted in Stock 3.0.35 PID-1 initramfs), following relative, absolute, and multi-hop symlinks
/// strictly inside `root` (max 8 hops) while rejecting any `..` escape above `root`, symlink
/// loops, or non-regular targets.
pub fn resolve_under_root(root: &Path, target_path: &str) -> Option<PathBuf> {
    const MAX_HOPS: usize = 8;

    fn normalize_components(
        base: &[String],
        raw: &str,
        reset_to_root: bool,
    ) -> Option<Vec<String>> {
        let mut parts: Vec<String> = if reset_to_root {
            Vec::new()
        } else {
            base.to_vec()
        };
        for comp in raw.split('/') {
            match comp {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                seg => {
                    if seg.contains('\\') || seg.bytes().any(|b| b == 0) {
                        return None;
                    }
                    parts.push(seg.to_string());
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts)
    }

    let mut cur_parts = normalize_components(&[], target_path, true)?;

    for _hop in 0..=MAX_HOPS {
        // Walk prefixes so symlinks on parent directories (e.g. /sbin -> /usr/sbin) are resolved
        // inside `root` too!
        let mut resolved_step: Option<Vec<String>> = None;
        for idx in 0..cur_parts.len() {
            let mut prefix_path = root.to_path_buf();
            for seg in &cur_parts[..=idx] {
                prefix_path.push(seg);
            }
            let meta = std::fs::symlink_metadata(&prefix_path).ok()?;
            if meta.file_type().is_symlink() {
                let link_target = std::fs::read_link(&prefix_path).ok()?;
                let link_str = link_target.to_str()?;
                let parent_parts = &cur_parts[..idx];
                let mut next =
                    normalize_components(parent_parts, link_str, link_target.is_absolute())?;
                next.extend_from_slice(&cur_parts[idx + 1..]);
                resolved_step = Some(next);
                break;
            }
            if idx + 1 == cur_parts.len() {
                if meta.file_type().is_file() {
                    return Some(prefix_path);
                }
                return None;
            }
        }
        cur_parts = resolved_step?;
    }
    None
}

/// Parse the `PT_INTERP` dynamic linker path from a 32-bit little-endian ARM ELF binary (or
/// return `None` for static ELFs). Used by PID-1 Flash-Helper to invoke Stock's dynamically linked
/// `/sbin/mkfs.relfs`, `/sbin/fsck.relfs`, and `/sbin/mkfs.ext4` from RO `/newroot` without chroot.
pub fn parse_elf_pt_interp(elf_bytes: &[u8]) -> Option<String> {
    if elf_bytes.len() < 52
        || &elf_bytes[0..4] != b"\x7fELF"
        || elf_bytes[4] != 1
        || elf_bytes[5] != 1
    {
        return None;
    }
    let e_phoff = u32::from_le_bytes(elf_bytes[28..32].try_into().ok()?) as usize;
    let e_phentsize = u16::from_le_bytes(elf_bytes[42..44].try_into().ok()?) as usize;
    let e_phnum = u16::from_le_bytes(elf_bytes[44..46].try_into().ok()?) as usize;
    if e_phentsize < 32 || e_phnum > 64 {
        return None;
    }
    for idx in 0..e_phnum {
        let off = e_phoff.checked_add(idx.checked_mul(e_phentsize)?)?;
        let end = off.checked_add(32)?;
        if end > elf_bytes.len() {
            break;
        }
        let p_type = u32::from_le_bytes(elf_bytes[off..off + 4].try_into().ok()?);
        if p_type == 3 {
            let p_offset =
                u32::from_le_bytes(elf_bytes[off + 4..off + 8].try_into().ok()?) as usize;
            let p_filesz =
                u32::from_le_bytes(elf_bytes[off + 16..off + 20].try_into().ok()?) as usize;
            let seg_end = p_offset.checked_add(p_filesz)?;
            if p_filesz == 0 || p_filesz > 256 || seg_end > elf_bytes.len() {
                return None;
            }
            let raw = &elf_bytes[p_offset..seg_end];
            let nul_end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let interp = std::str::from_utf8(&raw[..nul_end]).ok()?.trim();
            if interp.starts_with('/')
                && !interp.contains("..")
                && !interp.contains('\\')
                && interp.bytes().all(|b| (0x20..=0x7e).contains(&b))
            {
                return Some(interp.to_string());
            }
            return None;
        }
    }
    None
}

fn resolve_module_set(modules_root: &Path, osrelease: &str, rel_paths: &[&str]) -> Vec<PathBuf> {
    let has_all_mods = |base: &Path| -> Option<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(rel_paths.len());
        for rel in rel_paths {
            let p = base.join(rel);
            let meta = std::fs::symlink_metadata(&p).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            paths.push(p);
        }
        Some(paths)
    };

    let primary = modules_root.join(osrelease);
    if let Some(found) = has_all_mods(&primary) {
        return found;
    }
    if osrelease != "3.0.35" {
        let fallback_3035 = modules_root.join("3.0.35");
        if let Some(found) = has_all_mods(&fallback_3035) {
            return found;
        }
    }
    if let Ok(rd) = std::fs::read_dir(modules_root) {
        let mut entries: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .collect();
        entries.sort();
        for dir in entries {
            if let Some(found) = has_all_mods(&dir) {
                return found;
            }
        }
    }
    rel_paths.iter().map(|rel| primary.join(rel)).collect()
}

/// Resolve Stock's 4 eMMC/SDHCI `.ko` module paths (`mmc_core -> sdhci -> sdhci-platform ->
/// mmc_block`) inside `<rootfs_root>/lib/modules/` in exact dependency order.
pub fn resolve_mmc_module_paths(rootfs_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(
        &rootfs_root.join("lib/modules"),
        osrelease,
        &MMC_MODULE_REL_PATHS,
    )
}

/// Resolve Stock's 3 FlashFX `.ko` module paths under `modules_root` (`/lib/modules`), checking:
/// 1. `<modules_root>/<osrelease>/kernel/datalight/...`
/// 2. `<modules_root>/3.0.35/kernel/datalight/...` (handles `-localversion` kernel suffixes)
/// 3. Deterministic sorted scan of `<modules_root>/*` for any firmware revision directory that
///    contains all 3 non-symlink regular `.ko` files.
pub fn resolve_flashfx_module_paths(modules_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(modules_root, osrelease, &FLASHFX_MODULE_REL_PATHS)
}

/// Resolve Stock's 3 `relfs` `.ko` module paths (`relos.ko`, `reliance.ko`, `relfs.ko`).
pub fn resolve_relfs_module_paths(modules_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(modules_root, osrelease, &RELFS_MODULE_REL_PATHS)
}

/// Resolve Stock's 3 `ext4` `.ko` module paths (`mbcache.ko`, `jbd2/jbd2.ko`, `ext4/ext4.ko`)
/// inside `<rootfs_root>/lib/modules/` in exact dependency order (P0-3).
pub fn resolve_ext4_module_paths(rootfs_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(
        &rootfs_root.join("lib/modules"),
        osrelease,
        &EXT4_MODULE_REL_PATHS,
    )
}

/// Resolve a kernel module and its transitive dependencies in `insmod` order (dependencies first,
/// target last) by parsing Stock's `/lib/modules/<release>/modules.dep`. Rejects `..`, absolute
/// paths, and symlinks; returns empty when `modules.dep` or `target_ko_name` is absent.
pub fn resolve_modules_dep_chain(
    rootfs_root: &Path,
    osrelease: &str,
    target_ko_name: &str,
) -> Vec<PathBuf> {
    let modules_root = rootfs_root.join("lib/modules");
    let mut dirs: Vec<PathBuf> = vec![modules_root.join(osrelease)];
    if osrelease != "3.0.35" {
        dirs.push(modules_root.join("3.0.35"));
    }
    if let Ok(rd) = std::fs::read_dir(&modules_root) {
        let mut extra: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .filter(|p| !dirs.contains(p))
            .collect();
        extra.sort();
        dirs.extend(extra);
    }

    for dir in dirs {
        if let Some(resolved) = resolve_modules_dep_chain_in_dir(&dir, target_ko_name) {
            return resolved;
        }
    }
    Vec::new()
}

fn safe_modules_dep_rel(s: &str) -> Option<String> {
    let trimmed = s.trim();
    let rel = trimmed.strip_prefix('/').unwrap_or(trimmed);
    // Reject traversal or non-relative module entries outside `kernel/`.
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || rel.contains("..")
        || rel.contains('\\')
        || !rel.ends_with(".ko")
    {
        return None;
    }
    Some(rel.to_string())
}

fn visit_modules_dep(
    key: &str,
    map: &std::collections::BTreeMap<String, Vec<String>>,
    visiting: &mut std::collections::BTreeSet<String>,
    visited: &mut std::collections::BTreeSet<String>,
    order: &mut Vec<String>,
) {
    if visited.contains(key) || !visiting.insert(key.to_string()) {
        return;
    }
    if let Some(deps) = map.get(key) {
        for d in deps {
            visit_modules_dep(d, map, visiting, visited, order);
        }
    }
    visiting.remove(key);
    if visited.insert(key.to_string()) {
        order.push(key.to_string());
    }
}

fn resolve_modules_dep_chain_in_dir(dir: &Path, target_ko_name: &str) -> Option<Vec<PathBuf>> {
    let dep_path = dir.join("modules.dep");
    let dep_meta = std::fs::symlink_metadata(&dep_path).ok()?;
    if !dep_meta.file_type().is_file() || dep_meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let txt = std::fs::read_to_string(&dep_path).ok()?;
    let mut dep_map: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut target_key: Option<String> = None;
    for line in txt.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let Some(mod_rel) = safe_modules_dep_rel(lhs) else {
            continue;
        };
        let deps: Vec<String> = rhs
            .split_whitespace()
            .filter_map(safe_modules_dep_rel)
            .collect();
        if target_key.is_none()
            && Path::new(&mod_rel).file_name().and_then(|n| n.to_str()) == Some(target_ko_name)
        {
            target_key = Some(mod_rel.clone());
        }
        dep_map.insert(mod_rel, deps);
    }

    let root_key = target_key?;
    let mut visiting = std::collections::BTreeSet::new();
    let mut visited = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    visit_modules_dep(&root_key, &dep_map, &mut visiting, &mut visited, &mut order);

    let mut resolved = Vec::with_capacity(order.len());
    for rel in order {
        let full = dir.join(&rel);
        match std::fs::symlink_metadata(&full) {
            Ok(m) if m.file_type().is_file() => resolved.push(full),
            _ => return None,
        }
    }
    (!resolved.is_empty()).then_some(resolved)
}

/// Resolve the user's own `spidev.ko` inside a read-only mounted Stock rootfs (`<root>/lib/modules/`),
/// checking `<osrelease>`, `"3.0.35"`, and a deterministic sorted scan of `<root>/lib/modules/*`.
/// Rejects symlinks and returns `None` when absent.
pub fn resolve_spidev_module_path(rootfs_root: &Path, osrelease: &str) -> Option<PathBuf> {
    let modules_root = rootfs_root.join("lib/modules");
    let check_dir = |base: &Path| -> Option<PathBuf> {
        let p = base.join(SPIDEV_MODULE_REL_PATH);
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if meta.file_type().is_file() {
            Some(p)
        } else {
            None
        }
    };
    if let Some(p) = check_dir(&modules_root.join(osrelease)) {
        return Some(p);
    }
    if osrelease != "3.0.35"
        && let Some(p) = check_dir(&modules_root.join("3.0.35"))
    {
        return Some(p);
    }
    if let Ok(rd) = std::fs::read_dir(&modules_root) {
        let mut entries: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .collect();
        entries.sort();
        for dir in entries {
            if let Some(p) = check_dir(&dir) {
                return Some(p);
            }
        }
    }
    None
}
