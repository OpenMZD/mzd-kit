// SPDX-License-Identifier: GPL-3.0-or-later
//! Docker-backed ARMv7 BSP & OS artifact builders (`xtask build-*`).
//!
//! Keeps `xtask` strictly to non-Rust / cross-container OS assembly that `cargo` cannot perform
//! natively; ELF verification, CPIO/tar/Zstd packing, and MZD1 sealing delegate directly to
//! `mzd-check`, `mzd-pack`, `goblin`, and `sha2`.

pub mod armhf;
pub mod base_image;
pub mod etnaviv;
pub mod slim_radio;
pub mod stage1;
pub mod sysroot;

use goblin::elf::Elf;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Run an external command, streaming stdout/stderr directly and failing loudly on non-zero exit.
pub fn run_status(cmd: &mut Command, label: &str) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("failed to spawn `{label}`: {e}"))?;
    if !status.success() {
        return Err(format!(
            "`{label}` failed with exit status {}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string())
        ));
    }
    Ok(())
}

/// Run an external command and return trimmed UTF-8 stdout.
pub fn run_capture(cmd: &mut Command, label: &str) -> Result<String, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn `{label}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`{label}` failed (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim().to_string())
        .map_err(|_| format!("`{label}` emitted non-UTF-8 stdout"))
}

/// Compute lowercase hex SHA-256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let digest = Sha256::digest(&data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

/// Reject dangerous output paths (`/`, `/usr`, `/etc`, `..`, symlinks, and `/tmp` on macOS Colima).
pub fn ensure_safe_out_dir(
    raw: &Path,
    flag: &str,
    reject_macos_tmp: bool,
) -> Result<PathBuf, String> {
    for comp in raw.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(format!(
                "refusing parent traversal (`..`) in {flag}: {}",
                raw.display()
            ));
        }
    }
    if let Ok(meta) = fs::symlink_metadata(raw) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "{flag} must be a real non-symlink directory: {}",
                raw.display()
            ));
        }
    }
    fs::create_dir_all(raw).map_err(|e| format!("mkdir {}: {e}", raw.display()))?;
    let canon =
        fs::canonicalize(raw).map_err(|e| format!("canonicalize {}: {e}", raw.display()))?;
    let s = canon.to_string_lossy();
    const PROTECTED: &[&str] = &[
        "/",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/private/etc",
        "/System",
        "/dev",
        "/proc",
        "/sys",
    ];
    for p in PROTECTED {
        if s == *p || (*p != "/" && s.starts_with(&format!("{p}/"))) {
            return Err(format!("refusing protected system path for {flag}: {s}"));
        }
    }
    if reject_macos_tmp
        && cfg!(target_os = "macos")
        && (s == "/tmp"
            || s.starts_with("/tmp/")
            || s == "/private/tmp"
            || s.starts_with("/private/tmp/"))
    {
        return Err(format!(
            "on macOS/Colima, {flag} cannot reside under /tmp ({s}); pass a path under $HOME or repo build/"
        ));
    }
    Ok(canon)
}

/// Return current POSIX `uid:gid` strings on Unix (or `0:0` on non-Unix).
pub fn host_uid_gid() -> (String, String) {
    #[cfg(unix)]
    {
        let uid =
            run_capture(Command::new("id").arg("-u"), "id -u").unwrap_or_else(|_| "0".to_string());
        let gid =
            run_capture(Command::new("id").arg("-g"), "id -g").unwrap_or_else(|_| "0".to_string());
        (uid, gid)
    }
    #[cfg(not(unix))]
    {
        ("0".to_string(), "0".to_string())
    }
}

/// Ensure a Docker image exists locally; if absent, build it from `dockerfile` and `context`.
pub fn ensure_docker_image(tag: &str, dockerfile: &Path, context: &Path) -> Result<(), String> {
    let ok = Command::new("docker")
        .args(["image", "inspect", tag])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to run docker: {e}"))?
        .success();
    if ok {
        return Ok(());
    }
    println!(
        "[xtask] Building Docker image {tag} from {} ...",
        dockerfile.display()
    );
    run_status(
        Command::new("docker")
            .arg("build")
            .arg("-f")
            .arg(dockerfile)
            .arg("-t")
            .arg(tag)
            .arg(context),
        "docker build",
    )
}

/// Parse an ELF32 ARM file via `goblin` and return its `DT_NEEDED` libraries.
pub fn elf_needed_libs(path: &Path) -> Result<Vec<String>, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let elf = Elf::parse(&data).map_err(|e| format!("parse ELF {}: {e}", path.display()))?;
    Ok(elf.libraries.into_iter().map(String::from).collect())
}

/// Parse an ELF file via `goblin` and verify that it contains a 20-byte SHA-1 `NT_GNU_BUILD_ID`.
pub fn has_sha1_gnu_build_id(path: &Path) -> Result<bool, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let elf = Elf::parse(&data).map_err(|e| format!("parse ELF {}: {e}", path.display()))?;
    let Some(notes) = elf.iter_note_sections(&data, None) else {
        return Ok(false);
    };
    for note in notes.flatten() {
        if note.n_type == goblin::elf::note::NT_GNU_BUILD_ID
            && note.name == "GNU"
            && note.desc.len() == 20
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check if an ELF contains an undefined dynamic symbol matching `sym_name`.
pub fn elf_imports_dynsym(path: &Path, sym_name: &str) -> Result<bool, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let elf = Elf::parse(&data).map_err(|e| format!("parse ELF {}: {e}", path.display()))?;
    for sym in elf.dynsyms.iter() {
        if sym.st_shndx == goblin::elf::section_header::SHN_UNDEF as usize
            && elf.dynstrtab.get_at(sym.st_name) == Some(sym_name)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Resolve a symlink inside a jailed root directory (never escaping `root_canon`).
pub fn resolve_jailed_file(root_canon: &Path, rel: &Path) -> Option<PathBuf> {
    let mut cur = root_canon.join(rel);
    for _ in 0..16 {
        let meta = fs::symlink_metadata(&cur).ok()?;
        if !meta.file_type().is_symlink() {
            let real = fs::canonicalize(&cur).ok()?;
            return (real.starts_with(root_canon) && real.is_file()).then_some(real);
        }
        let tgt = fs::read_link(&cur).ok()?;
        cur = if tgt.is_absolute() {
            root_canon.join(tgt.strip_prefix("/").ok()?)
        } else {
            cur.parent()?.join(tgt)
        };
    }
    None
}

/// Verify transitive `DT_NEEDED` closure for `entry_elfs` inside `lib_dirs` (jailed to `root`).
pub fn verify_elf_dt_needed_closure(
    root: &Path,
    lib_dirs: &[PathBuf],
    entry_elfs: &[PathBuf],
    allowed_external: &BTreeSet<&str>,
) -> Result<usize, String> {
    let root_canon =
        fs::canonicalize(root).map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
    let mut visited = BTreeSet::new();
    let mut queue: Vec<PathBuf> = entry_elfs.to_vec();
    while let Some(cur) = queue.pop() {
        let canon =
            fs::canonicalize(&cur).map_err(|e| format!("canonicalize {}: {e}", cur.display()))?;
        if !visited.insert(canon.clone()) {
            continue;
        }
        for lib in elf_needed_libs(&canon)? {
            if lib.starts_with("ld-linux") || allowed_external.contains(lib.as_str()) {
                continue;
            }
            let found = lib_dirs.iter().find_map(|d| {
                let rel = d.strip_prefix(&root_canon).ok()?.join(&lib);
                resolve_jailed_file(&root_canon, &rel)
            });
            match found {
                Some(p) => {
                    if !visited.contains(&p) {
                        queue.push(p);
                    }
                }
                None => {
                    return Err(format!(
                        "unresolved DT_NEEDED `{lib}` required by {}",
                        canon.display()
                    ));
                }
            }
        }
    }
    Ok(visited.len())
}
