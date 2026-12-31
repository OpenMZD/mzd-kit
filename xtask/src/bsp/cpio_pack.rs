// SPDX-License-Identifier: GPL-3.0-or-later
//! Reproducible pure-Rust SVR4 `newc` (`070701`) CPIO packer preserving POSIX modes, symlinks,
//! multi-way hardlinks (matching GNU `cpio -o -H newc`), and inline character device nodes.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Inline character device node `(rel_path, mode_with_S_IFCHR, rdev_major, rdev_minor)`.
pub type CharDevSpec<'a> = (&'a str, u32, u32, u32);

struct NewcHdr<'a> {
    ino: u32,
    mode: u32,
    nlink: u32,
    rmajor: u32,
    rminor: u32,
    name: &'a str,
    data: &'a [u8],
}

enum EntryKind {
    Dir {
        mode: u32,
    },
    Symlink {
        target: Vec<u8>,
    },
    Regular {
        path: PathBuf,
        mode: u32,
        dev_ino: (u64, u64),
    },
    CharDev {
        mode: u32,
        major: u32,
        minor: u32,
    },
}

fn push_pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn write_newc_record(out: &mut Vec<u8>, h: &NewcHdr<'_>) -> Result<(), String> {
    let namesize = h.name.len() + 1;
    let filesize = h.data.len();
    write!(
        out,
        "070701{:08x}{:08x}0000000000000000{:08x}00000000{:08x}0000000300000001{:08x}{:08x}{:08x}00000000",
        h.ino, h.mode, h.nlink, filesize, h.rmajor, h.rminor, namesize
    )
    .map_err(|e| format!("format cpio header: {e}"))?;
    out.extend_from_slice(h.name.as_bytes());
    out.push(0);
    push_pad4(out);
    out.extend_from_slice(h.data);
    push_pad4(out);
    Ok(())
}

type StageEntryMap = BTreeMap<String, EntryKind>;
type HardlinkCounts = HashMap<(u64, u64), u32>;

fn collect_stage_entries(
    stage_dir: &Path,
    extra_char_devs: &[CharDevSpec<'_>],
) -> Result<(StageEntryMap, HardlinkCounts), String> {
    let mut entries: BTreeMap<String, EntryKind> = BTreeMap::new();
    let mut link_counts: HashMap<(u64, u64), u32> = HashMap::new();

    for ent in WalkDir::new(stage_dir).follow_links(false) {
        let ent = ent.map_err(|e| format!("walk {}: {e}", stage_dir.display()))?;
        if ent.path() == stage_dir {
            continue;
        }
        let rel = ent
            .path()
            .strip_prefix(stage_dir)
            .map_err(|e| format!("strip_prefix: {e}"))?
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 path: {}", ent.path().display()))?
            .replace('\\', "/");
        let meta = fs::symlink_metadata(ent.path())
            .map_err(|e| format!("lstat {}: {e}", ent.path().display()))?;
        let ft = meta.file_type();
        if ft.is_dir() {
            let mode = 0o040_000 | (meta.permissions().mode() & 0o7777);
            entries.insert(rel, EntryKind::Dir { mode });
        } else if ft.is_symlink() {
            let tgt = fs::read_link(ent.path())
                .map_err(|e| format!("readlink {}: {e}", ent.path().display()))?;
            let bytes = tgt
                .to_str()
                .ok_or_else(|| format!("non-UTF-8 symlink target: {}", ent.path().display()))?
                .as_bytes()
                .to_vec();
            entries.insert(rel, EntryKind::Symlink { target: bytes });
        } else if ft.is_file() {
            let key = (meta.dev(), meta.ino());
            *link_counts.entry(key).or_insert(0) += 1;
            let mode = 0o100_000 | (meta.permissions().mode() & 0o7777);
            entries.insert(
                rel,
                EntryKind::Regular {
                    path: ent.into_path(),
                    mode,
                    dev_ino: key,
                },
            );
        }
    }

    for &(rel, mode, major, minor) in extra_char_devs {
        entries.insert(rel.to_string(), EntryKind::CharDev { mode, major, minor });
    }
    Ok((entries, link_counts))
}

/// Pack `stage_dir` plus optional inline character devices into a deterministic SVR4 `newc`
/// CPIO archive (`uid=0`, `gid=0`, `mtime=0`, `LC_ALL=C` byte-order sort).
pub fn write_reproducible_newc_cpio(
    stage_dir: &Path,
    extra_char_devs: &[CharDevSpec<'_>],
) -> Result<Vec<u8>, String> {
    let (entries, link_counts) = collect_stage_entries(stage_dir, extra_char_devs)?;

    let mut out = Vec::with_capacity(4 * 1024 * 1024);
    let mut next_ino = 1u32;
    let mut assigned_ino: HashMap<(u64, u64), u32> = HashMap::new();
    let mut emitted_links: HashMap<(u64, u64), u32> = HashMap::new();

    for (name, kind) in &entries {
        match kind {
            EntryKind::Dir { mode } => {
                let ino = next_ino;
                next_ino += 1;
                write_newc_record(
                    &mut out,
                    &NewcHdr {
                        ino,
                        mode: *mode,
                        nlink: 2,
                        rmajor: 0,
                        rminor: 0,
                        name,
                        data: &[],
                    },
                )?;
            }
            EntryKind::Symlink { target } => {
                let ino = next_ino;
                next_ino += 1;
                write_newc_record(
                    &mut out,
                    &NewcHdr {
                        ino,
                        mode: 0o120_777,
                        nlink: 1,
                        rmajor: 0,
                        rminor: 0,
                        name,
                        data: target,
                    },
                )?;
            }
            EntryKind::Regular {
                path,
                mode,
                dev_ino,
            } => {
                let total = *link_counts.get(dev_ino).unwrap_or(&1);
                let ino = *assigned_ino.entry(*dev_ino).or_insert_with(|| {
                    let id = next_ino;
                    next_ino += 1;
                    id
                });
                let seen = emitted_links.entry(*dev_ino).or_insert(0);
                *seen += 1;
                let is_last = *seen == total;
                let data = if is_last {
                    fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?
                } else {
                    Vec::new()
                };
                write_newc_record(
                    &mut out,
                    &NewcHdr {
                        ino,
                        mode: *mode,
                        nlink: total,
                        rmajor: 0,
                        rminor: 0,
                        name,
                        data: &data,
                    },
                )?;
            }
            EntryKind::CharDev { mode, major, minor } => {
                let ino = next_ino;
                next_ino += 1;
                write_newc_record(
                    &mut out,
                    &NewcHdr {
                        ino,
                        mode: *mode,
                        nlink: 1,
                        rmajor: *major,
                        rminor: *minor,
                        name,
                        data: &[],
                    },
                )?;
            }
        }
    }

    write_newc_record(
        &mut out,
        &NewcHdr {
            ino: 0,
            mode: 0,
            nlink: 1,
            rmajor: 0,
            rminor: 0,
            name: "TRAILER!!!",
            data: &[],
        },
    )?;
    Ok(out)
}
