// SPDX-License-Identifier: GPL-3.0-or-later
//! Reproducible, fail-closed kernel patch & DTS synchronization for `--kernel-vol`.
//!
//! Uses standard `git` stored in `<linux_dir>/.mzd-git` (invisible to Kbuild's
//! `scripts/setlocalversion`, which only checks `.git`, and atomically cleared if `linux/` is
//! replaced) paired with out-of-tree Kbuild (`O=/build/obj`):
//! - First run on a pristine upstream tree creates baseline tag `mzd-pristine` (and resets
//!   `obj_dir` so replacing `linux/` never links stale `.o` files).
//! - Identical committed patch + DTS SHA-256 stamp AND clean working tree (including ignored
//!   files): fast no-op (~0.2 s) keeping `/build/obj` warm.
//! - Added, edited, or deleted patch/DTS, or out-of-band edit: `git reset --hard mzd-pristine` +
//!   `git clean -fdx -e /.mzd-git`, then applies every patch strictly forward (`-N -F 0`), copies
//!   the board `.dts` files, and commits the synced state.
//! - Legacy untracked dirty volumes (pre-built or pre-patched without `.mzd-git`): fail closed.

use super::{copy_file_mode, run_status, sha256_file};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GIT_DIR_NAME: &str = ".mzd-git";
const PRISTINE_TAG: &str = "mzd-pristine";
const STAMP_FILE: &str = ".mzd-patch-stamp";
const OBJ_PRISTINE_OID_FILE: &str = ".mzd-pristine-oid";
const STAMP_HEADER: &str = "mzd-kernel-patches-git-v1\n";

/// Synchronize `linux_dir` with `patches_dir/*.patch` and extra board files `(src, dst_rel)`,
/// and keep `obj_dir` bound to the pristine baseline OID.
pub fn sync_kernel_patches(
    linux_dir: &Path,
    obj_dir: &Path,
    patches_dir: &Path,
    extra_files: &[(&Path, &str)],
) -> Result<(), String> {
    if !linux_dir.is_dir() {
        return Err(format!(
            "kernel source dir missing: {}",
            linux_dir.display()
        ));
    }
    let git_dir = linux_dir.join(GIT_DIR_NAME);
    let patches = collect_sorted_patches(patches_dir)?;
    let desired_stamp = compute_stamp(&patches, extra_files)?;

    let (was_tracked, pristine_oid) = if fs::symlink_metadata(&git_dir).is_ok() {
        if !git_dir.is_dir() {
            return Err(format!(
                "corrupt `{GIT_DIR_NAME}` (not a directory) in {}; \
                 delete the volume and extract a fresh Linux tarball",
                linux_dir.display()
            ));
        }
        let Some(oid) = resolve_pristine_oid(linux_dir, &git_dir)? else {
            return Err(format!(
                "corrupt `{GIT_DIR_NAME}` without `{PRISTINE_TAG}` baseline in {}; \
                 delete the volume and extract a fresh Linux tarball",
                linux_dir.display()
            ));
        };
        (true, oid)
    } else {
        reject_untracked_dirty_tree(linux_dir, extra_files)?;
        let oid = init_pristine_baseline(linux_dir, &git_dir)?;
        (false, oid)
    };

    sync_obj_dir_baseline(obj_dir, &pristine_oid, !was_tracked)?;

    if was_tracked && is_up_to_date(linux_dir, &git_dir, &desired_stamp)? {
        eprintln!(
            "[xtask] kernel patches up-to-date ({} patches)",
            patches.len()
        );
        return Ok(());
    }

    if was_tracked {
        reset_to_pristine(linux_dir, &git_dir)?;
    }

    if let Err(err) = apply_patches_and_extras(linux_dir, &patches, extra_files, &desired_stamp) {
        let rollback_note = match reset_to_pristine(linux_dir, &git_dir) {
            Ok(()) => String::new(),
            Err(re) => format!(" (pristine reset also failed: {re})"),
        };
        if !was_tracked {
            // Leave an untracked volume untracked so legacy pre-patched volumes keep failing closed.
            let cleanup_note = match fs::remove_dir_all(&git_dir) {
                Ok(()) => String::new(),
                Err(ce) => format!(" (remove `{GIT_DIR_NAME}` also failed: {ce})"),
            };
            return Err(format!(
                "kernel patch apply failed on untracked volume {}: {err}{rollback_note}{cleanup_note}. \
                 If this is a legacy reused --kernel-vol, delete it and extract a fresh Linux tarball.",
                linux_dir.display()
            ));
        }
        return Err(format!("{err}{rollback_note}"));
    }

    commit_tree(linux_dir, &git_dir, "mzd-patches")?;
    eprintln!(
        "[xtask] kernel patches synced ({}, applied {} patches)",
        if was_tracked {
            "reset to pristine"
        } else {
            "fresh tree"
        },
        patches.len()
    );
    Ok(())
}

/// Wipe and recreate `obj_dir` whenever `linux_dir` was freshly initialized or its `mzd-pristine`
/// OID changed, preventing Kbuild from linking stale `.o` files across kernel tree replacements.
fn sync_obj_dir_baseline(
    obj_dir: &Path,
    pristine_oid: &str,
    force_reset: bool,
) -> Result<(), String> {
    let oid_file = obj_dir.join(OBJ_PRISTINE_OID_FILE);
    let matches = !force_reset
        && match fs::read_to_string(&oid_file) {
            Ok(s) => s.trim() == pristine_oid,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(format!("read {}: {e}", oid_file.display())),
        };
    if matches {
        return Ok(());
    }
    if fs::symlink_metadata(obj_dir).is_ok() {
        fs::remove_dir_all(obj_dir)
            .map_err(|e| format!("reset stale kernel obj dir {}: {e}", obj_dir.display()))?;
    }
    fs::create_dir_all(obj_dir).map_err(|e| format!("mkdir {}: {e}", obj_dir.display()))?;
    fs::write(&oid_file, format!("{pristine_oid}\n"))
        .map_err(|e| format!("write {}: {e}", oid_file.display()))
}

fn base_git_cmd() -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "mzd-kit")
        .env("GIT_AUTHOR_EMAIL", "mzd-kit@local")
        .env("GIT_COMMITTER_NAME", "mzd-kit")
        .env("GIT_COMMITTER_EMAIL", "mzd-kit@local")
        .env("GIT_AUTHOR_DATE", "1970-01-01 00:00:00 +0000")
        .env("GIT_COMMITTER_DATE", "1970-01-01 00:00:00 +0000")
        .args([
            "-c",
            "safe.directory=*",
            "-c",
            "gc.auto=0",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
    cmd
}

fn git_cmd(linux_dir: &Path, git_dir: &Path) -> Command {
    let mut cmd = base_git_cmd();
    cmd.current_dir(linux_dir)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(linux_dir);
    cmd
}

fn run_git_status(cmd: &mut Command, label: &str) -> Result<(), String> {
    let status = cmd.status().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            format!(
                "failed to spawn `{label}`: git not found — rebuild the kernel-builder image \
                 from bsp/docker/Dockerfile.kernel-builder (or omit --kernel-image to auto-build \
                 the content-hashed tag)"
            )
        } else {
            format!("failed to spawn `{label}`: {e}")
        }
    })?;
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

fn resolve_pristine_oid(linux_dir: &Path, git_dir: &Path) -> Result<Option<String>, String> {
    let out = git_cmd(linux_dir, git_dir)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{PRISTINE_TAG}"),
        ])
        .output()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "spawn git rev-parse: git not found — rebuild the kernel-builder image \
                 from bsp/docker/Dockerfile.kernel-builder (or omit --kernel-image to auto-build \
                 the content-hashed tag)"
                    .to_string()
            } else {
                format!("spawn git rev-parse: {e}")
            }
        })?;
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!oid.is_empty()).then_some(oid))
}

fn init_pristine_baseline(linux_dir: &Path, git_dir: &Path) -> Result<String, String> {
    run_git_status(
        base_git_cmd().args(["init", "-q", "--bare"]).arg(git_dir),
        "git init pristine kernel baseline",
    )?;
    let init_res = (|| -> Result<String, String> {
        run_git_status(
            git_cmd(linux_dir, git_dir).args(["config", "core.bare", "false"]),
            "git config core.bare=false",
        )?;
        let exclude = git_dir.join("info/exclude");
        let existing = match fs::read_to_string(&exclude) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("read {}: {e}", exclude.display())),
        };
        let sep = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        fs::write(&exclude, format!("{existing}{sep}/{GIT_DIR_NAME}\n"))
            .map_err(|e| format!("write {}: {e}", exclude.display()))?;
        commit_tree(linux_dir, git_dir, "mzd-pristine")?;
        run_git_status(
            git_cmd(linux_dir, git_dir).args(["tag", "-f", PRISTINE_TAG]),
            "git tag mzd-pristine",
        )?;
        resolve_pristine_oid(linux_dir, git_dir)?
            .ok_or_else(|| format!("missing `{PRISTINE_TAG}` OID immediately after tag creation"))
    })();
    if let Err(err) = init_res {
        let cleanup_note = match fs::remove_dir_all(git_dir) {
            Ok(()) => String::new(),
            Err(ce) => format!(" (cleanup `{GIT_DIR_NAME}` also failed: {ce})"),
        };
        return Err(format!("{err}{cleanup_note}"));
    }
    init_res
}

fn commit_tree(linux_dir: &Path, git_dir: &Path, msg: &str) -> Result<(), String> {
    // Force-add all files (ignoring Linux's `.gitignore` rules) except `/.mzd-git` so upstream
    // tarball files matching `.gitignore` patterns and `.mzd-patch-stamp` are always tracked.
    run_git_status(
        git_cmd(linux_dir, git_dir).args([
            "add",
            "-A",
            "-f",
            "--",
            ".",
            &format!(":!/{GIT_DIR_NAME}"),
        ]),
        &format!("git add ({msg})"),
    )?;
    run_git_status(
        git_cmd(linux_dir, git_dir).args(["commit", "-q", "--allow-empty", "-m", msg]),
        &format!("git commit ({msg})"),
    )
}

fn reset_to_pristine(linux_dir: &Path, git_dir: &Path) -> Result<(), String> {
    run_git_status(
        git_cmd(linux_dir, git_dir).args(["reset", "-q", "--hard", PRISTINE_TAG]),
        "git reset --hard mzd-pristine",
    )?;
    run_git_status(
        git_cmd(linux_dir, git_dir).args([
            "clean",
            "-fdx",
            "-q",
            "-e",
            &format!("/{GIT_DIR_NAME}"),
        ]),
        "git clean kernel tree",
    )
}

fn is_up_to_date(linux_dir: &Path, git_dir: &Path, desired_stamp: &str) -> Result<bool, String> {
    // Verify the committed stamp at HEAD (not just an untracked working-tree file) so HEAD is
    // proven to be the synced patch commit rather than `mzd-pristine`.
    let head_stamp = git_cmd(linux_dir, git_dir)
        .args(["show", &format!("HEAD:{STAMP_FILE}")])
        .output()
        .map_err(|e| format!("spawn git show HEAD:{STAMP_FILE}: {e}"))?;
    if !head_stamp.status.success() {
        return Ok(false);
    }
    if String::from_utf8_lossy(&head_stamp.stdout) != desired_stamp {
        return Ok(false);
    }
    // Include `--ignored=matching` so stray `.config`, `*.o`, or dotfiles matching Linux's
    // `.gitignore` inside `/build/linux` are caught instead of silently skipped. Git still emits
    // `!! .mzd-git/` for the excluded internal git dir, so allow only that exact NUL entry.
    let out = git_cmd(linux_dir, git_dir)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ])
        .output()
        .map_err(|e| format!("spawn git status kernel tree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`git status kernel tree` failed with exit status {}",
            out.status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string())
        ));
    }
    let allowed = format!("!! {GIT_DIR_NAME}/");
    let clean = out
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .all(|entry| entry == allowed.as_bytes());
    Ok(clean)
}

fn apply_patches_and_extras(
    linux_dir: &Path,
    patches: &[PathBuf],
    extra_files: &[(&Path, &str)],
    desired_stamp: &str,
) -> Result<(), String> {
    for p in patches {
        let f = File::open(p).map_err(|e| format!("open {}: {e}", p.display()))?;
        run_status(
            Command::new("patch")
                .current_dir(linux_dir)
                .args([
                    "-p1",
                    "-f",
                    "-N",
                    "-F",
                    "0",
                    "-r",
                    "/dev/null",
                    "-V",
                    "none",
                    "--no-backup-if-mismatch",
                ])
                .stdin(Stdio::from(f)),
            &format!("apply kernel patch {}", p.display()),
        )?;
    }
    for &(src, dst_rel) in extra_files {
        copy_file_mode(src, &linux_dir.join(dst_rel), 0o644)?;
    }
    fs::write(linux_dir.join(STAMP_FILE), desired_stamp)
        .map_err(|e| format!("write {STAMP_FILE}: {e}"))
}

fn collect_sorted_patches(patches_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut patches = Vec::new();
    let entries = fs::read_dir(patches_dir)
        .map_err(|e| format!("read kernel patches {}: {e}", patches_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read entry in {}: {e}", patches_dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("patch") {
            patches.push(path);
        }
    }
    patches.sort();
    Ok(patches)
}

fn compute_stamp(patches: &[PathBuf], extra_files: &[(&Path, &str)]) -> Result<String, String> {
    let mut out = String::from(STAMP_HEADER);
    for p in patches {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("non-UTF-8 patch filename: {}", p.display()))?;
        out.push_str(&format!("{}  patch:{name}\n", sha256_file(p)?));
    }
    for &(src, dst_rel) in extra_files {
        out.push_str(&format!("{}  extra:{dst_rel}\n", sha256_file(src)?));
    }
    Ok(out)
}

fn reject_untracked_dirty_tree(
    linux_dir: &Path,
    extra_files: &[(&Path, &str)],
) -> Result<(), String> {
    for sentinel in [
        ".config",
        "include/config/auto.conf",
        "arch/arm/boot/zImage",
        STAMP_FILE,
    ]
    .into_iter()
    .chain(extra_files.iter().map(|&(_, dst_rel)| dst_rel))
    {
        if fs::symlink_metadata(linux_dir.join(sentinel)).is_ok() {
            return Err(format!(
                "untracked pre-built kernel tree at {} (found `{sentinel}` without `{GIT_DIR_NAME}`): \
                 cannot prove pristine upstream state; delete the legacy volume and extract a fresh Linux tarball",
                linux_dir.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::run_capture;
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    struct TempVol {
        root: PathBuf,
        linux: PathBuf,
        obj: PathBuf,
        patches: PathBuf,
        dts: PathBuf,
    }

    impl TempVol {
        fn new(label: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("mzd-kgit-{label}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let linux = root.join("linux");
            let obj = root.join("obj");
            let patches = root.join("patches");
            let dts = root.join("board.dts");
            fs::create_dir_all(&linux).unwrap();
            fs::create_dir_all(&patches).unwrap();
            fs::write(&dts, "/dts-v1/;\n").unwrap();
            Self {
                root,
                linux,
                obj,
                patches,
                dts,
            }
        }

        fn write_linux(&self, rel: &str, body: &str) {
            let p = self.linux.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }

        fn read_linux(&self, rel: &str) -> String {
            fs::read_to_string(self.linux.join(rel)).unwrap()
        }

        fn write_patch(&self, name: &str, body: &str) {
            fs::write(self.patches.join(name), body).unwrap();
        }
    }

    impl Drop for TempVol {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    const LINUX_GITIGNORE: &str = ".*\n!.gitignore\n*.o\n*.patch\n*.bin\n";

    const PATCH_01: &str = "\
--- a/drivers/foo.c
+++ b/drivers/foo.c
@@ -1,3 +1,3 @@
 int a = 1;
-int b = 2;
+int b = 20;
 int c = 3;
";

    const PATCH_02_MR: &str = "\
--- a/drivers/wl12xx.c
+++ b/drivers/wl12xx.c
@@ -1,2 +1,2 @@
-const char *fw = \"sr\";
+const char *fw = \"mr\";
 int end = 0;
";

    const PATCH_03_NEW: &str = "\
--- /dev/null
+++ b/drivers/newdir/vdic.c
@@ -0,0 +1,2 @@
+/* m2m driver */
+int ok = 1;
";

    #[test]
    fn sync_handles_linux_gitignore_deleted_patches_and_obj_invalidation() {
        let vol = TempVol::new("cycle");
        vol.write_linux(".gitignore", LINUX_GITIGNORE);
        vol.write_linux(".upstream-marker", "keep-me\n");
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 2;\nint c = 3;\n");
        vol.write_linux(
            "drivers/wl12xx.c",
            "const char *fw = \"sr\";\nint end = 0;\n",
        );
        vol.write_patch("0001-foo.patch", PATCH_01);
        vol.write_patch("0002-mr.patch", PATCH_02_MR);
        vol.write_patch("0003-new.patch", PATCH_03_NEW);
        let extras = [(vol.dts.as_path(), "arch/arm/boot/dts/board.dts")];

        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap();
        assert!(
            !vol.linux.join(".git").exists(),
            "must not pollute Kbuild .git"
        );
        assert_eq!(
            vol.read_linux("drivers/wl12xx.c"),
            "const char *fw = \"mr\";\nint end = 0;\n"
        );
        assert!(vol.linux.join("drivers/newdir/vdic.c").is_file());

        // Simulate a warm Kbuild artifact in obj/ and verify the fast no-op path truly triggers.
        fs::write(vol.obj.join("built.o"), "warm").unwrap();
        let git_dir = vol.linux.join(GIT_DIR_NAME);
        let desired =
            compute_stamp(&collect_sorted_patches(&vol.patches).unwrap(), &extras).unwrap();
        assert!(is_up_to_date(&vol.linux, &git_dir, &desired).unwrap());
        let head_before = run_capture(
            git_cmd(&vol.linux, &git_dir).args(["rev-parse", "HEAD"]),
            "rev-parse HEAD",
        )
        .unwrap();
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap();
        let head_after = run_capture(
            git_cmd(&vol.linux, &git_dir).args(["rev-parse", "HEAD"]),
            "rev-parse HEAD",
        )
        .unwrap();
        assert_eq!(head_before, head_after, "fast no-op must not re-commit");
        assert!(vol.obj.join("built.o").is_file());

        // Ignored stray files (.config, *.o) and out-of-band edits in linux/ must be caught & cleaned,
        // while upstream ignored files (.upstream-marker) survive git clean -fdx.
        vol.write_linux(".config", "STRAY=y\n");
        assert!(!is_up_to_date(&vol.linux, &git_dir, &desired).unwrap());
        vol.write_linux("drivers/stray.o", "junk");
        vol.write_linux("drivers/foo.c", "CORRUPTED\n");
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap();
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 20;\nint c = 3;\n"
        );
        assert_eq!(vol.read_linux(".upstream-marker"), "keep-me\n");
        assert!(!vol.linux.join(".config").exists());
        assert!(!vol.linux.join("drivers/stray.o").exists());
        assert!(
            vol.obj.join("built.o").is_file(),
            "same pristine tree keeps obj/ warm"
        );

        // Deleting MR + new-file patches restores pristine wl12xx.c and removes newdir/vdic.c.
        fs::remove_file(vol.patches.join("0002-mr.patch")).unwrap();
        fs::remove_file(vol.patches.join("0003-new.patch")).unwrap();
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap();
        assert_eq!(
            vol.read_linux("drivers/wl12xx.c"),
            "const char *fw = \"sr\";\nint end = 0;\n"
        );
        assert!(!vol.linux.join("drivers/newdir/vdic.c").exists());
        assert_eq!(vol.read_linux(".upstream-marker"), "keep-me\n");
        assert!(vol.obj.join("built.o").is_file());

        // Replacing linux/ completely must invalidate stale obj/.
        fs::remove_dir_all(&vol.linux).unwrap();
        vol.write_linux(".gitignore", LINUX_GITIGNORE);
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 2;\nint c = 3;\n");
        vol.write_linux(
            "drivers/wl12xx.c",
            "const char *fw = \"sr\";\nint end = 0;\n",
        );
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap();
        assert!(
            !vol.obj.join("built.o").exists(),
            "fresh linux/ must reset stale obj/"
        );
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 20;\nint c = 3;\n"
        );
    }

    #[test]
    fn sync_failed_edit_rolls_back_without_bricking_tracked_volume() {
        let vol = TempVol::new("rollback");
        vol.write_linux(".gitignore", LINUX_GITIGNORE);
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 2;\nint c = 3;\n");
        vol.write_patch("0001-foo.patch", PATCH_01);
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &[]).unwrap();

        vol.write_patch(
            "0001-foo.patch",
            "--- a/drivers/foo.c\n+++ b/drivers/foo.c\n@@ -1,3 +1,3 @@\n int a = 1;\n-WRONG\n+int b = 20;\n int c = 3;\n",
        );
        assert!(sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &[]).is_err());
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 2;\nint c = 3;\n"
        );
        assert!(!vol.linux.join("drivers/foo.c.orig").exists());

        // Fixing the patch succeeds cleanly on the same tracked volume.
        vol.write_patch("0001-foo.patch", PATCH_01);
        sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &[]).unwrap();
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 20;\nint c = 3;\n"
        );
    }

    #[test]
    fn sync_fails_closed_on_untracked_legacy_dirty_volume() {
        let vol = TempVol::new("legacy");
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 20;\nint c = 3;\n");
        vol.write_linux("arch/arm/boot/dts/board.dts", "/dts-v1/;\n");
        vol.write_patch("0001-foo.patch", PATCH_01);
        let extras = [(vol.dts.as_path(), "arch/arm/boot/dts/board.dts")];

        let err = sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap_err();
        assert!(
            err.contains("untracked pre-built kernel tree"),
            "got: {err}"
        );

        // Without extra sentinel, an already-patched untracked tree fails closed & drops .mzd-git.
        fs::remove_file(vol.linux.join("arch/arm/boot/dts/board.dts")).unwrap();
        let err = sync_kernel_patches(&vol.linux, &vol.obj, &vol.patches, &extras).unwrap_err();
        assert!(err.contains("untracked volume"), "got: {err}");
        assert!(!vol.linux.join(GIT_DIR_NAME).exists());
    }
}
