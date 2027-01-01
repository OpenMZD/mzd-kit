// SPDX-License-Identifier: GPL-3.0-or-later
//! Reproducible, fail-closed kernel patch & DTS synchronization for `--kernel-vol`.
//!
//! Uses standard `git` stored in `<linux_dir>/.mzd-git` (invisible to Kbuild's
//! `scripts/setlocalversion`, which only checks `.git`, and atomically cleared if `linux/` is
//! replaced) paired with out-of-tree Kbuild (`O=/build/obj`):
//! - First run on a pristine upstream tree creates an annotated-free baseline tag `mzd-pristine`.
//! - Identical patch + DTS SHA-256 stamp AND clean working tree: fast no-op (~0.2 s) keeping
//!   `/build/obj` warm.
//! - Added, edited, or deleted patch/DTS, or out-of-band edit: `git reset --hard mzd-pristine` +
//!   `git clean -fdx -e .mzd-git`, then applies every patch strictly forward (`-N -F 0`), copies
//!   the board `.dts` files, and commits the synced state.
//! - Legacy untracked dirty volumes (pre-built or pre-patched without `.mzd-git`): fail closed.

use super::{copy_file_mode, run_capture, run_status, sha256_file};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GIT_DIR_NAME: &str = ".mzd-git";
const PRISTINE_TAG: &str = "mzd-pristine";
const STAMP_FILE: &str = ".mzd-patch-stamp";
const STAMP_HEADER: &str = "mzd-kernel-patches-git-v1\n";

/// Synchronize `linux_dir` with `patches_dir/*.patch` and extra board files `(src, dst_rel)`.
pub fn sync_kernel_patches(
    linux_dir: &Path,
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

    let was_tracked = if git_dir.exists() {
        if !git_dir.is_dir() || !has_pristine_tag(linux_dir, &git_dir)? {
            return Err(format!(
                "corrupt `{GIT_DIR_NAME}` without `{PRISTINE_TAG}` baseline in {}; \
                 delete the volume and extract a fresh Linux tarball",
                linux_dir.display()
            ));
        }
        true
    } else {
        reject_untracked_dirty_tree(linux_dir)?;
        init_pristine_baseline(linux_dir, &git_dir)?;
        false
    };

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
            let _ = fs::remove_dir_all(&git_dir);
            return Err(format!(
                "kernel patch apply failed on untracked volume {}: {err}{rollback_note}. \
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

fn git_cmd(linux_dir: &Path, git_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "safe.directory=*"])
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(linux_dir)
        .env("GIT_AUTHOR_NAME", "mzd-kit")
        .env("GIT_AUTHOR_EMAIL", "mzd-kit@local")
        .env("GIT_COMMITTER_NAME", "mzd-kit")
        .env("GIT_COMMITTER_EMAIL", "mzd-kit@local")
        .env("GIT_AUTHOR_DATE", "1970-01-01 00:00:00 +0000")
        .env("GIT_COMMITTER_DATE", "1970-01-01 00:00:00 +0000");
    cmd
}

fn has_pristine_tag(linux_dir: &Path, git_dir: &Path) -> Result<bool, String> {
    let status = git_cmd(linux_dir, git_dir)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{PRISTINE_TAG}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("spawn git rev-parse: {e}"))?;
    Ok(status.success())
}

fn init_pristine_baseline(linux_dir: &Path, git_dir: &Path) -> Result<(), String> {
    run_status(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(git_dir),
        "git init pristine kernel baseline",
    )?;
    run_status(
        git_cmd(linux_dir, git_dir).args(["config", "core.bare", "false"]),
        "git config core.bare=false",
    )?;
    let exclude = git_dir.join("info/exclude");
    let existing = match fs::read_to_string(&exclude) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read {}: {e}", exclude.display())),
    };
    fs::write(&exclude, format!("{existing}{GIT_DIR_NAME}\n"))
        .map_err(|e| format!("write {}: {e}", exclude.display()))?;
    commit_tree(linux_dir, git_dir, "mzd-pristine")?;
    run_status(
        git_cmd(linux_dir, git_dir).args(["tag", "-f", PRISTINE_TAG]),
        "git tag mzd-pristine",
    )
}

fn commit_tree(linux_dir: &Path, git_dir: &Path, msg: &str) -> Result<(), String> {
    run_status(
        git_cmd(linux_dir, git_dir).args(["add", "-A"]),
        &format!("git add ({msg})"),
    )?;
    run_status(
        git_cmd(linux_dir, git_dir).args(["commit", "-q", "--allow-empty", "-m", msg]),
        &format!("git commit ({msg})"),
    )
}

fn reset_to_pristine(linux_dir: &Path, git_dir: &Path) -> Result<(), String> {
    run_status(
        git_cmd(linux_dir, git_dir).args(["reset", "-q", "--hard", PRISTINE_TAG]),
        "git reset --hard mzd-pristine",
    )?;
    run_status(
        git_cmd(linux_dir, git_dir).args(["clean", "-fdx", "-q", "-e", GIT_DIR_NAME]),
        "git clean kernel tree",
    )
}

fn is_up_to_date(linux_dir: &Path, git_dir: &Path, desired_stamp: &str) -> Result<bool, String> {
    let stamp_path = linux_dir.join(STAMP_FILE);
    let existing = match fs::read_to_string(&stamp_path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("read {}: {e}", stamp_path.display())),
    };
    if existing != desired_stamp {
        return Ok(false);
    }
    let status = run_capture(
        git_cmd(linux_dir, git_dir).args(["status", "--porcelain", "--untracked-files=all"]),
        "git status kernel tree",
    )?;
    Ok(status.is_empty())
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

fn reject_untracked_dirty_tree(linux_dir: &Path) -> Result<(), String> {
    for sentinel in [
        ".config",
        "include/config/auto.conf",
        "arch/arm/boot/zImage",
        "arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu.dts",
        "arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu-fastboot.dts",
    ] {
        if linux_dir.join(sentinel).exists() {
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
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    struct TempVol {
        root: PathBuf,
        linux: PathBuf,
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
            let patches = root.join("patches");
            let dts = root.join("board.dts");
            fs::create_dir_all(&linux).unwrap();
            fs::create_dir_all(&patches).unwrap();
            fs::write(&dts, "/dts-v1/;\n").unwrap();
            Self {
                root,
                linux,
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
    fn sync_applies_reverts_deleted_and_heals_out_of_band_edits() {
        let vol = TempVol::new("cycle");
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 2;\nint c = 3;\n");
        vol.write_linux(
            "drivers/wl12xx.c",
            "const char *fw = \"sr\";\nint end = 0;\n",
        );
        vol.write_patch("0001-foo.patch", PATCH_01);
        vol.write_patch("0002-mr.patch", PATCH_02_MR);
        vol.write_patch("0003-new.patch", PATCH_03_NEW);
        let extras = [(vol.dts.as_path(), "arch/arm/boot/dts/board.dts")];

        sync_kernel_patches(&vol.linux, &vol.patches, &extras).unwrap();
        assert!(
            !vol.linux.join(".git").exists(),
            "must not pollute Kbuild .git"
        );
        assert_eq!(
            vol.read_linux("drivers/wl12xx.c"),
            "const char *fw = \"mr\";\nint end = 0;\n"
        );
        assert!(vol.linux.join("drivers/newdir/vdic.c").is_file());

        // Fast no-op when unchanged.
        sync_kernel_patches(&vol.linux, &vol.patches, &extras).unwrap();

        // Out-of-band edit or stray file is detected and healed.
        vol.write_linux("drivers/foo.c", "CORRUPTED\n");
        vol.write_linux("stray.c", "junk\n");
        sync_kernel_patches(&vol.linux, &vol.patches, &extras).unwrap();
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 20;\nint c = 3;\n"
        );
        assert!(!vol.linux.join("stray.c").exists());

        // Deleting MR + new-file patches restores pristine wl12xx.c and removes newdir/vdic.c.
        fs::remove_file(vol.patches.join("0002-mr.patch")).unwrap();
        fs::remove_file(vol.patches.join("0003-new.patch")).unwrap();
        sync_kernel_patches(&vol.linux, &vol.patches, &extras).unwrap();
        assert_eq!(
            vol.read_linux("drivers/wl12xx.c"),
            "const char *fw = \"sr\";\nint end = 0;\n"
        );
        assert!(!vol.linux.join("drivers/newdir/vdic.c").exists());
    }

    #[test]
    fn sync_failed_edit_rolls_back_without_bricking_tracked_volume() {
        let vol = TempVol::new("rollback");
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 2;\nint c = 3;\n");
        vol.write_patch("0001-foo.patch", PATCH_01);
        sync_kernel_patches(&vol.linux, &vol.patches, &[]).unwrap();

        vol.write_patch(
            "0001-foo.patch",
            "--- a/drivers/foo.c\n+++ b/drivers/foo.c\n@@ -1,3 +1,3 @@\n int a = 1;\n-WRONG\n+int b = 20;\n int c = 3;\n",
        );
        assert!(sync_kernel_patches(&vol.linux, &vol.patches, &[]).is_err());
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 2;\nint c = 3;\n"
        );
        assert!(!vol.linux.join("drivers/foo.c.orig").exists());

        // Fixing the patch succeeds cleanly on the same tracked volume.
        vol.write_patch("0001-foo.patch", PATCH_01);
        sync_kernel_patches(&vol.linux, &vol.patches, &[]).unwrap();
        assert_eq!(
            vol.read_linux("drivers/foo.c"),
            "int a = 1;\nint b = 20;\nint c = 3;\n"
        );
    }

    #[test]
    fn sync_fails_closed_on_untracked_legacy_dirty_volume() {
        let vol = TempVol::new("legacy");
        vol.write_linux("drivers/foo.c", "int a = 1;\nint b = 20;\nint c = 3;\n");
        vol.write_linux(".config", "CONFIG_ARM=y\n");
        vol.write_patch("0001-foo.patch", PATCH_01);

        let err = sync_kernel_patches(&vol.linux, &vol.patches, &[]).unwrap_err();
        assert!(
            err.contains("untracked pre-built kernel tree"),
            "got: {err}"
        );

        // Without .config, an already-patched untracked tree fails closed and removes .mzd-git.
        fs::remove_file(vol.linux.join(".config")).unwrap();
        let err = sync_kernel_patches(&vol.linux, &vol.patches, &[]).unwrap_err();
        assert!(err.contains("untracked volume"), "got: {err}");
        assert!(!vol.linux.join(GIT_DIR_NAME).exists());
    }
}
