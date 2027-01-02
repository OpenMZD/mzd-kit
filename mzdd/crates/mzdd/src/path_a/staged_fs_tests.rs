// SPDX-License-Identifier: GPL-3.0-or-later
//! Filesystem quarantine, verification, single-file atomic promotion, and rollback unit tests
//! for `ApplyStaged` (`.mzd`-only).

use super::*;
use mzd_protocol::AckStatus;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn unique_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!("/tmp/mzd-s-{tag}-{}-{n}", std::process::id()))
}

pub(super) fn write_mock_ok_helper(path: &Path) {
    let sha = "a".repeat(64);
    let json_ok = format!(
        "{{\"status\":\"BUNDLE_VERIFY_OK\",\"schema\":2,\"board\":\"mazda-gen1-imx6q\",\"name\":\"DemoOS\",\"version\":\"2.0.0\",\
         \"kernel\":{{\"path\":\"os/zImage\",\"bytes\":1024,\"sha256\":\"{sha}\"}},\
         \"dtb\":{{\"path\":\"os/board.dtb\",\"bytes\":512,\"sha256\":\"{sha}\"}},\
         \"initramfs\":{{\"path\":\"os/initramfs.cpio.zst\",\"bytes\":6,\"sha256\":\"{sha}\"}},\
         \"initramfs_install_error\":null}}"
    );
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"mzb1\" ]; then exit 0; fi\nprintf '%s\\n' '{json_ok}'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

pub(super) fn setup_p4_src(p4: &Path, marker: &str) -> PathBuf {
    let src = p4.join(STAGED_UPDATE_SRC_REL);
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    let mut payload = b"PK\x03\x04".to_vec();
    payload.extend_from_slice(marker.as_bytes());
    std::fs::write(&src, payload).unwrap();
    src
}

fn read_marker(path: &Path) -> String {
    let raw = std::fs::read(path).unwrap();
    String::from_utf8(raw[4..].to_vec()).unwrap()
}

#[test]
fn staged_update_quarantine_rejects_missing_bad_magic_and_symlink_ancestors() {
    let base = unique_dir("quarantine-symlinks");
    let p4 = base.join("p4");
    let persist_mzd = p4.join("mzd-boot/persist/mzd");
    let src = p4.join(STAGED_UPDATE_SRC_REL);
    let verifying = p4.join(STAGED_UPDATE_VERIFYING_REL);
    std::fs::create_dir_all(&persist_mzd).unwrap();

    // Missing source & non-ZIP magic fail closed.
    assert_eq!(
        quarantine_staged_update_atomic(&p4).unwrap_err().status,
        AckStatus::BadRequest
    );
    std::fs::write(&src, b"not-a-zip-file").unwrap();
    let bad_magic = quarantine_staged_update_atomic(&p4).unwrap_err();
    assert_eq!(bad_magic.status, AckStatus::BadRequest);
    assert!(bad_magic.detail.contains("bad magic"));

    // Directory at staged-update.mzd rejected fail-closed.
    std::fs::remove_file(&src).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    assert_eq!(
        quarantine_staged_update_atomic(&p4).unwrap_err().status,
        AckStatus::BadRequest
    );
    std::fs::remove_dir_all(&src).unwrap();

    // Symlink source rejected fail-closed.
    let outside = base.join("outside.mzd");
    std::fs::write(&outside, b"PK\x03\x04outside").unwrap();
    std::os::unix::fs::symlink(&outside, &src).unwrap();
    assert_eq!(
        quarantine_staged_update_atomic(&p4).unwrap_err().status,
        AckStatus::BadRequest
    );
    std::fs::remove_file(&src).unwrap();

    // Symlink ancestor (`persist/mzd`) rejected fail-closed before touching anything.
    let outside_dir = base.join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::remove_dir_all(&persist_mzd).unwrap();
    std::os::unix::fs::symlink(&outside_dir, &persist_mzd).unwrap();
    assert_eq!(
        quarantine_staged_update_atomic(&p4).unwrap_err().status,
        AckStatus::BadRequest
    );
    std::fs::remove_file(&persist_mzd).unwrap();
    std::fs::create_dir_all(&persist_mzd).unwrap();

    // Symlink stale `.verifying.mzd` rejected fail-closed.
    setup_p4_src(&p4, "v2");
    std::os::unix::fs::symlink(&outside, &verifying).unwrap();
    assert_eq!(
        quarantine_staged_update_atomic(&p4).unwrap_err().status,
        AckStatus::BadRequest
    );
    assert_eq!(read_marker(&src), "v2");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn staged_update_quarantine_and_promote_replace_stale_files_and_reject_symlink_dst() {
    let base = unique_dir("quarantine-promote");
    let p4 = base.join("p4");
    let src = setup_p4_src(&p4, "v2");
    let verifying = p4.join(STAGED_UPDATE_VERIFYING_REL);
    let dst = p4.join(STAGED_UPDATE_DST_REL);

    // Stale non-symlink `.verifying.mzd` is unlinked and `src` is moved out of Guest space atomically.
    std::fs::write(&verifying, b"PK\x03\x04leftover").unwrap();
    let q = quarantine_staged_update_atomic(&p4).unwrap();
    assert_eq!(q.verifying_file, verifying);
    assert!(
        !src.exists(),
        "quarantine must move file out of Guest space"
    );
    assert_eq!(read_marker(&verifying), "v2");

    // Symlink destination rejected fail-closed without touching outside target.
    let outside_dst = base.join("outside-dst.mzd");
    std::fs::write(&outside_dst, b"PK\x03\x04keep").unwrap();
    std::os::unix::fs::symlink(&outside_dst, &dst).unwrap();
    assert_eq!(
        promote_quarantined_staged_update_atomic(&p4, &q.verifying_file)
            .unwrap_err()
            .status,
        AckStatus::BadRequest
    );
    assert_eq!(read_marker(&outside_dst), "keep");
    std::fs::remove_file(&dst).unwrap();

    // Directory destination rejected fail-closed.
    std::fs::create_dir_all(&dst).unwrap();
    assert_eq!(
        promote_quarantined_staged_update_atomic(&p4, &q.verifying_file)
            .unwrap_err()
            .status,
        AckStatus::BadRequest
    );
    std::fs::remove_dir_all(&dst).unwrap();

    // Existing regular destination atomically replaced in a single rename(2).
    std::fs::write(&dst, b"PK\x03\x04stale").unwrap();
    assert_eq!(
        promote_quarantined_staged_update_atomic(&p4, &q.verifying_file).unwrap(),
        dst
    );
    assert!(!verifying.exists());
    assert_eq!(read_marker(&dst), "v2");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn staged_update_verify_bundle_and_install_error_guards() {
    let base = unique_dir("verify-guards");
    std::fs::create_dir_all(&base).unwrap();
    let mzd = base.join("staged-update.verifying.mzd");
    std::fs::write(&mzd, b"PK\x03\x04payload").unwrap();

    let mock_ok = base.join("mock-mzd-boot-ok");
    write_mock_ok_helper(&mock_ok);
    let cancel = StagedCancelControl::new();
    let timeout = Duration::from_secs(5);

    let verified = verify_staged_bundle_file_cancellable(&mock_ok, &mzd, &cancel, timeout).unwrap();
    assert_eq!(verified.info.name, "DemoOS");
    assert_eq!(
        verified.initramfs_rel_path.as_deref(),
        Some("os/initramfs.cpio.zst")
    );
    assert_eq!(verified.initramfs_install_error, None);

    // Non-null `initramfs_install_error` from `mzd-boot verify-bundle --json` fails closed!
    let sha = "a".repeat(64);
    let json_live_only = format!(
        "{{\"status\":\"BUNDLE_VERIFY_OK\",\"schema\":2,\"board\":\"mazda-gen1-imx6q\",\"name\":\"DemoOS\",\"version\":\"2.0.0\",\
         \"kernel\":{{\"path\":\"os/zImage\",\"bytes\":1024,\"sha256\":\"{sha}\"}},\
         \"dtb\":{{\"path\":\"os/board.dtb\",\"bytes\":512,\"sha256\":\"{sha}\"}},\
         \"initramfs\":{{\"path\":\"os/initramfs.cpio.gz\",\"bytes\":6,\"sha256\":\"{sha}\"}},\
         \"initramfs_install_error\":\"gzip initramfs is live-only\"}}"
    );
    let mock_live_only = base.join("mock-live-only");
    std::fs::write(
        &mock_live_only,
        format!("#!/bin/sh\nprintf '%s\\n' '{json_live_only}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&mock_live_only, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err_gz =
        verify_staged_bundle_file_cancellable(&mock_live_only, &mzd, &cancel, timeout).unwrap_err();
    assert_eq!(err_gz.status, AckStatus::BadRequest);
    assert!(err_gz.detail.contains("gzip initramfs is live-only"));

    // Symlink `.mzd` fails closed before spawning helper.
    let sym = base.join("sym.mzd");
    std::os::unix::fs::symlink(&mzd, &sym).unwrap();
    assert_eq!(
        verify_staged_bundle_file_cancellable(&mock_ok, &sym, &cancel, timeout)
            .unwrap_err()
            .status,
        AckStatus::BadRequest
    );

    // Non-zero exit surfaces stderr.
    let mock_fail = base.join("mock-mzd-boot-fail");
    std::fs::write(
        &mock_fail,
        "#!/bin/sh\necho 'sha256 mismatch on os/zImage' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_fail, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err_fail =
        verify_staged_bundle_file_cancellable(&mock_fail, &mzd, &cancel, timeout).unwrap_err();
    assert_eq!(err_fail.status, AckStatus::BadRequest);
    assert!(err_fail.detail.contains("sha256 mismatch on os/zImage"));

    assert_eq!(
        verify_staged_bundle_file_cancellable(&base.join("no-such-bin"), &mzd, &cancel, timeout)
            .unwrap_err()
            .status,
        AckStatus::Unsupported
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn staged_update_commit_rolls_back_next_action_and_file_on_syncfs_mzb1_and_preemption() {
    let base = unique_dir("rollback");
    let p4 = base.join("p4");
    let src = p4.join(STAGED_UPDATE_SRC_REL);
    let dst = p4.join(STAGED_UPDATE_DST_REL);
    let next_action = p4.join("mzd-boot/next-action");

    // 1. syncfs failure unlinks next-action AND restores staged-update.mzd back to src.
    setup_p4_src(&p4, "syncfs-retry");
    let q1 = quarantine_staged_update_atomic(&p4).unwrap();
    let mut arm_called = false;
    let err_sync = commit_verified_staged_update_with(
        &p4,
        &q1.verifying_file,
        |_| Err(std::io::Error::other("simulated syncfs EIO")),
        || {
            arm_called = true;
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(err_sync.status, AckStatus::Unsupported);
    assert!(!arm_called, "MZB1 must never arm after syncfs failure");
    assert!(!next_action.exists(), "next-action must be unlinked");
    assert!(!dst.exists(), "staged-update.mzd must not remain stranded");
    assert_eq!(read_marker(&src), "syncfs-retry");

    // 2. MZB1 arming failure unlinks next-action AND restores staged-update.mzd back to src.
    let q2 = quarantine_staged_update_atomic(&p4).unwrap();
    let err_mzb1 = commit_verified_staged_update_with(
        &p4,
        &q2.verifying_file,
        |_| Ok(()),
        || Err("boot1 write error".to_owned()),
    )
    .unwrap_err();
    assert_eq!(err_mzb1.status, AckStatus::Unsupported);
    assert!(!next_action.exists(), "next-action must be unlinked");
    assert!(!dst.exists(), "staged-update.mzd must be restored to src");
    assert_eq!(read_marker(&src), "syncfs-retry");

    // 3. Post-commit preemption rollback disarms MZB1, unlinks next-action, and restores src.
    let q3 = quarantine_staged_update_atomic(&p4).unwrap();
    let promoted =
        commit_verified_staged_update_with(&p4, &q3.verifying_file, |_| Ok(()), || Ok(()))
            .expect("commit succeeds");
    assert!(next_action.is_file());
    assert!(promoted.is_file());
    let mut disarmed = false;
    rollback_committed_staged_update_with(
        &p4,
        &promoted,
        || {
            disarmed = true;
            Ok(())
        },
        |_| Ok(()),
    );
    assert!(disarmed, "MZB1 disarm must execute on post-commit rollback");
    assert!(!next_action.exists());
    assert!(!dst.exists());
    assert_eq!(read_marker(&src), "syncfs-retry");

    // 4. If Guest already wrote a fresh src during rollback, do NOT clobber it.
    let q4 = quarantine_staged_update_atomic(&p4).unwrap();
    setup_p4_src(&p4, "fresh-upload");
    restore_staged_update_file_to_src(&p4, &q4.verifying_file);
    assert!(!q4.verifying_file.exists());
    assert_eq!(read_marker(&src), "fresh-upload");

    let _ = std::fs::remove_dir_all(&base);
}
