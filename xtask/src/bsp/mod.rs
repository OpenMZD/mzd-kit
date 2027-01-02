// SPDX-License-Identifier: GPL-3.0-or-later
//! Docker-backed ARMv7 BSP & OS artifact builders (`xtask build-*`).
//!
//! Keeps `xtask` strictly to non-Rust / cross-container OS assembly that `cargo` cannot perform
//! natively; ELF verification, CPIO/tar/Zstd packing, and MZD1 sealing delegate directly to
//! `mzd-check`, `mzd-pack`, `goblin`, and `sha2`.

pub mod armhf;
pub mod base_image;
pub mod base_verify;
pub mod cpio_pack;
pub mod etnaviv;
pub mod kernel_patches;
pub mod slim_radio;
pub mod stage1;
pub mod sysroot;

use goblin::elf::Elf;
use mzd_check::check_static_arm32_elf_bytes;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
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

/// Compute the content-hashed default Docker tag for `bsp/docker/Dockerfile.kernel-builder`.
pub fn kernel_builder_default_tag(repo: &Path) -> Result<String, String> {
    let dockerfile = repo.join("bsp/docker/Dockerfile.kernel-builder");
    let df_hash = sha256_file(&dockerfile)?;
    Ok(format!("mzd-kernel-builder:{}", &df_hash[..12]))
}

fn resolve_kernel_builder_tag(
    repo: &Path,
    image_override: Option<&str>,
    mzd_env: Option<&str>,
) -> Result<String, String> {
    for cand in [image_override, mzd_env].into_iter().flatten() {
        if !cand.is_empty() {
            return Ok(cand.to_string());
        }
    }
    kernel_builder_default_tag(repo)
}

/// Resolve and ensure the ARMv7 kernel/BSP Docker builder image exists locally.
///
/// Precedence: explicit CLI override > `MZD_KERNEL_IMAGE` >
/// content-hashed `mzd-kernel-builder:<sha12>` from `bsp/docker/Dockerfile.kernel-builder`.
/// Builds the image automatically if the resolved tag is absent locally.
pub fn ensure_kernel_builder_image(
    repo: &Path,
    image_override: Option<&str>,
) -> Result<String, String> {
    let env_mzd = std::env::var("MZD_KERNEL_IMAGE").ok();
    let tag = resolve_kernel_builder_tag(repo, image_override, env_mzd.as_deref())?;
    let dockerfile = repo.join("bsp/docker/Dockerfile.kernel-builder");
    ensure_docker_image(&tag, &dockerfile, &repo.join("bsp/docker"))?;
    Ok(tag)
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
            if lib.starts_with("ld-linux") {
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

/// Resolved image tag and Cargo cache volumes for `bsp/docker/Dockerfile.rust-armhf`.
pub struct RustArmhfDockerEnv {
    pub image_tag: String,
    pub reg_vol: String,
    pub git_vol: String,
    pub target_vol: String,
}

/// Resolve and ensure the Bookworm ARMv7 Rust cross-builder Docker image and Cargo cache volumes.
pub fn ensure_rust_armhf_docker_env(
    repo: &Path,
    image_override: Option<&str>,
) -> Result<RustArmhfDockerEnv, String> {
    let dockerfile = repo.join("bsp/docker/Dockerfile.rust-armhf");
    let df_hash = sha256_file(&dockerfile)?;
    let image_tag = image_override
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            std::env::var("MZD_ARMHF_IMAGE")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("mzd-kit-armhf:{}", &df_hash[..12]));
    ensure_docker_image(&image_tag, &dockerfile, &repo.join("bsp/docker"))?;

    let reg_vol = std::env::var("GREENLIGHT_CARGO_REG_VOL")
        .unwrap_or_else(|_| "mzd-cargo-registry".to_string());
    let git_vol =
        std::env::var("GREENLIGHT_CARGO_GIT_VOL").unwrap_or_else(|_| "mzd-cargo-git".to_string());
    let target_vol = std::env::var("MZD_CARGO_TARGET_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mzd-kit-cargo-target-armhf".to_string());

    Ok(RustArmhfDockerEnv {
        image_tag,
        reg_vol,
        git_vol,
        target_vol,
    })
}

/// Run a command inside a `Dockerfile.rust-armhf` container with repo mounted `/src:ro` and
/// Cargo cache volumes attached, copy `container_src` out to `host_dst`, and always remove the
/// container.
pub fn run_rust_armhf_docker_and_cp(
    repo: &Path,
    env: &RustArmhfDockerEnv,
    inner_cmd: &[&str],
    container_src: &str,
    host_dst: &Path,
    label: &str,
) -> Result<(), String> {
    let cid = run_capture(
        Command::new("docker")
            .args(["create", "-v"])
            .arg(format!("{}:/src:ro", repo.display()))
            .args(["-v", &format!("{}:/usr/local/cargo/registry", env.reg_vol)])
            .args(["-v", &format!("{}:/usr/local/cargo/git", env.git_vol)])
            .args(["-v", &format!("{}:/cargo-target", env.target_vol)])
            .args([
                "-e",
                "CARGO_TARGET_DIR=/cargo-target",
                "-w",
                "/src",
                &env.image_tag,
            ])
            .args(inner_cmd),
        &format!("docker create ({label})"),
    )?;

    let res = (|| -> Result<(), String> {
        run_status(
            Command::new("docker").args(["start", "-a", &cid]),
            &format!("docker start ({label})"),
        )?;
        run_status(
            Command::new("docker")
                .args(["cp", &format!("{cid}:{container_src}")])
                .arg(host_dst),
            &format!("docker cp ({label})"),
        )
    })();
    let _ = Command::new("docker").args(["rm", "-f", &cid]).status();
    res
}

/// Ensure a Linux Bookworm native-arch `xtask` binary exists for `--in-container` execution
/// inside the kernel-builder container. Honors `MZD_CONTAINER_XTASK` when prebuilt; otherwise
/// compiles `xtask` inside the Bookworm `rust:1.100.1` builder image and caches it atomically.
pub fn ensure_container_xtask(
    repo: &Path,
    rust_image_override: Option<&str>,
    offline: bool,
) -> Result<PathBuf, String> {
    if let Ok(prebuilt) = std::env::var("MZD_CONTAINER_XTASK") {
        if !prebuilt.is_empty() {
            let p = PathBuf::from(&prebuilt);
            if p.is_file() {
                return fs::canonicalize(&p)
                    .map_err(|e| format!("canonicalize MZD_CONTAINER_XTASK {}: {e}", p.display()));
            }
            return Err(format!(
                "MZD_CONTAINER_XTASK does not point to an existing file: {prebuilt}"
            ));
        }
    }

    let docker_env = ensure_rust_armhf_docker_env(repo, rust_image_override)?;
    let out_dir = repo.join("target/xtask-container");
    fs::create_dir_all(&out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
    let dest = out_dir.join("xtask");
    let tmp = out_dir.join(format!(".xtask.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);

    let mut inner: Vec<&str> = vec!["cargo", "build", "--locked"];
    if offline {
        inner.push("--offline");
    }
    inner.extend(["-p", "xtask", "--bin", "xtask"]);

    let res = (|| -> Result<PathBuf, String> {
        run_rust_armhf_docker_and_cp(
            repo,
            &docker_env,
            &inner,
            "/cargo-target/debug/xtask",
            &tmp,
            "xtask-container",
        )?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod xtask: {e}"))?;
        fs::rename(&tmp, &dest).map_err(|e| format!("rename xtask: {e}"))?;
        fs::canonicalize(&dest).map_err(|e| format!("canonicalize {}: {e}", dest.display()))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Download a tarball strictly over HTTPS with bounded retries/timeouts and fail-closed SHA-256.
pub fn fetch_verified_tarball(
    dest: &Path,
    expected_sha256: &str,
    urls: &[&str],
) -> Result<(), String> {
    if dest.is_file() && sha256_file(dest).ok().as_deref() == Some(expected_sha256) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let mut last_err = String::from("no download URLs provided");
    for &url in urls {
        let _ = fs::remove_file(dest);
        let status = Command::new("curl")
            .args([
                "-fsSL",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "15",
                "--max-time",
                "180",
                "--retry",
                "2",
                "--retry-delay",
                "2",
                // A long Retry-After (GitLab rate limit) moves on to the next mirror instead of waiting.
                "--retry-max-time",
                "300",
                "--retry-connrefused",
                url,
                "-o",
            ])
            .arg(dest)
            .status();
        match status {
            Ok(st) if st.success() => {
                let actual = sha256_file(dest)?;
                if actual == expected_sha256 {
                    return Ok(());
                }
                let _ = fs::remove_file(dest);
                return Err(format!(
                    "SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
                ));
            }
            Ok(st) => last_err = format!("curl `{url}` exited {:?}", st.code()),
            Err(e) => last_err = format!("spawn curl for `{url}`: {e}"),
        }
    }
    Err(format!(
        "failed to fetch verified tarball {}: {last_err}",
        dest.display()
    ))
}

/// Return all GNU symbol version definitions (`SHT_GNU_VERDEF`) exported by an ELF library.
pub fn elf_verdefs(path: &Path) -> Result<BTreeSet<String>, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let elf = Elf::parse(&data).map_err(|e| format!("parse ELF {}: {e}", path.display()))?;
    let mut out = BTreeSet::new();
    if let Some(ref vd_sec) = elf.verdef {
        for vd in vd_sec.iter() {
            for aux in vd.iter() {
                if let Some(name) = elf.dynstrtab.get_at(aux.vda_name) {
                    if !name.is_empty() {
                        out.insert(name.to_string());
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Return all GNU symbol version requirements `(soname, version)` (`SHT_GNU_VERNEED`) in an ELF.
pub fn elf_verneeds(path: &Path) -> Result<Vec<(String, String)>, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let elf = Elf::parse(&data).map_err(|e| format!("parse ELF {}: {e}", path.display()))?;
    let mut out = Vec::new();
    if let Some(ref vn_sec) = elf.verneed {
        for vn in vn_sec.iter() {
            let lib = elf.dynstrtab.get_at(vn.vn_file).unwrap_or("").to_string();
            for aux in vn.iter() {
                if let Some(ver) = elf.dynstrtab.get_at(aux.vna_name) {
                    if !lib.is_empty() && !ver.is_empty() {
                        out.push((lib.clone(), ver.to_string()));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Extract the exact compiled applet names from BusyBox's `applet_names` table (`\0[\0[[\0` .. `\0\0`).
pub fn parse_busybox_applet_names(bb_bytes: &[u8]) -> Result<BTreeSet<String>, String> {
    const ANCHOR: &[u8] = b"\x00[\x00[[\x00";
    let start = bb_bytes
        .windows(ANCHOR.len())
        .position(|w| w == ANCHOR)
        .ok_or_else(|| "unable to locate BusyBox applet_names table (\\0[\\0[[\\0)".to_string())?;
    let table_start = start + 1;
    let rel_end = bb_bytes[table_start..]
        .windows(2)
        .position(|w| w == b"\x00\x00")
        .ok_or_else(|| "unterminated BusyBox applet_names table".to_string())?;
    let table = &bb_bytes[table_start..table_start + rel_end];
    let applets = table
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    Ok(applets)
}

/// Verify a static ARM32 BusyBox ELF binary and assert all required applets exist in its
/// compiled `applet_names` table (never scanning unrelated strings in the full ELF).
pub fn verify_busybox_elf_and_applets(
    bb_bytes: &[u8],
    required_applets: &[&str],
) -> Result<(), String> {
    if bb_bytes.len() < 100 * 1024 {
        return Err(format!("BusyBox ELF too small ({} B)", bb_bytes.len()));
    }
    let rep = check_static_arm32_elf_bytes(bb_bytes, false, None);
    if !rep.is_ok() {
        return Err(format!(
            "BusyBox static ARM32 check failed: {:?}",
            rep.violations
        ));
    }
    let applets = parse_busybox_applet_names(bb_bytes)?;
    for &app in required_applets {
        if !applets.contains(app) {
            return Err(format!(
                "BusyBox applet_names table missing required applet `{app}`"
            ));
        }
    }
    Ok(())
}

/// Copy a regular file to `dst` (creating parent dirs and removing any existing symlink) with `mode`.
pub fn copy_file_mode(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(dst);
    fs::copy(src, dst).map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {:o} {}: {e}", mode, dst.display()))
}

/// Create/replace a POSIX symlink at `link_path` pointing to `target`.
pub fn symlink_force(target: &str, link_path: &Path) -> Result<(), String> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(link_path);
    symlink(target, link_path)
        .map_err(|e| format!("symlink {} -> {target}: {e}", link_path.display()))
}

/// Return host CPU count as a string (defaulting to `"4"`).
pub fn nproc_str(override_jobs: Option<usize>) -> String {
    if let Some(j) = override_jobs {
        return j.max(1).to_string();
    }
    std::thread::available_parallelism()
        .map(|n| n.get().to_string())
        .unwrap_or_else(|_| "4".to_string())
}

/// Apply `chown -R HOST_UID:HOST_GID` on container output paths when both env vars are set.
pub fn chown_from_env(paths: &[&Path]) {
    let uid = std::env::var("HOST_UID").ok().filter(|s| !s.is_empty());
    let gid = std::env::var("HOST_GID").ok().filter(|s| !s.is_empty());
    if let (Some(u), Some(g)) = (uid, gid) {
        let mut cmd = Command::new("chown");
        cmd.arg("-R").arg(format!("{u}:{g}"));
        for p in paths {
            if p.exists() {
                cmd.arg(p);
            }
        }
        let _ = cmd.status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_builder_tag_hashes_dockerfile_and_honors_override_precedence() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask lives under repo root");
        let expected_hash = sha256_file(&repo.join("bsp/docker/Dockerfile.kernel-builder"))
            .expect("hash Dockerfile.kernel-builder");
        let expected_tag = format!("mzd-kernel-builder:{}", &expected_hash[..12]);

        let default_tag = kernel_builder_default_tag(repo).expect("default tag");
        assert_eq!(default_tag, expected_tag);
        assert_eq!(
            resolve_kernel_builder_tag(repo, None, None).unwrap(),
            expected_tag
        );
        assert_eq!(
            resolve_kernel_builder_tag(repo, Some(""), Some("")).unwrap(),
            expected_tag
        );
        assert_eq!(
            resolve_kernel_builder_tag(repo, None, Some("mzd:env")).unwrap(),
            "mzd:env"
        );
        assert_eq!(
            resolve_kernel_builder_tag(repo, Some("cli:tag"), Some("mzd:env")).unwrap(),
            "cli:tag"
        );
    }
}
