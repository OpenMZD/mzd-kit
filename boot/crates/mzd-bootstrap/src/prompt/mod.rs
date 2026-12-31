// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Stock Mazda Opera `Dialog3Ctrl` 3-button USB prompt controller & orchestration.

mod actions;
mod http;

use crate::resolve_root_path;
use crate::sys::{
    DirLock, MAX_CARRIER_BYTES, UsbLog, copy_file_mode_0700, ensure_data_persist_rw, ignore_sighup,
    is_dir_non_symlink, is_live_usb_mount, is_regular_non_symlink, random_token_32hex,
    resolve_usb_carrier_bin, set_mode,
};
use anyhow::{Context, Result, bail};
use clap::Args;
use mzd_boot_kexec::manifest::{LiveUsbManifest, MAX_MANIFEST_BYTES, parse_manifest};
use mzd_boot_kexec::toob::read_regular_bounded;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, RecoveryStage,
    load_recovery_journal,
};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tiny_http::Server;

#[derive(Args)]
pub struct OemPromptArgs {
    #[arg(long)]
    pub usb_dir: PathBuf,
    #[arg(long, default_value = "/")]
    pub root: PathBuf,
    #[arg(long)]
    pub work_dir: Option<PathBuf>,
    #[arg(long)]
    pub lock_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 15567)]
    pub port: u16,
    #[arg(long, default_value_t = 120)]
    pub timeout_s: u64,
    #[arg(long)]
    pub no_remount: bool,
    #[arg(long)]
    pub no_reboot: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PromptCfg {
    token: String,
    port: u16,
    os_name: String,
    allow_install: bool,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_stage: Option<String>,
}

#[derive(Clone, Serialize)]
pub(super) struct PromptError {
    pub code: String,
    pub title: String,
    pub message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionLifecycle {
    Active,
    Rebooting,
    Closed,
}

pub(super) struct PromptState {
    pub token: String,
    pub cfg_json: String,
    pub usb_dir: PathBuf,
    pub work_dir: PathBuf,
    pub root: PathBuf,
    pub allow_install: bool,
    pub rev_fail_closed: bool,
    pub js_fetched: bool,
    pub lifecycle: SessionLifecycle,
    pub choice: Option<String>,
    pub error: Option<PromptError>,
    pub error_ack: bool,
}

pub(super) struct TwoStagePayloads {
    pub kexec_module_rel: PathBuf,
    pub kexec_module_sha256: String,
    pub stage2_overlay_rel: PathBuf,
    pub stage2_overlay_sha256: String,
}

pub(super) struct BundleInfo {
    pub os_label: String,
    pub clean_name: String,
    pub resume_op: Option<RecoveryOperation>,
    pub resume_stage: Option<RecoveryStage>,
    pub allow_install: bool,
    pub two_stage: Option<TwoStagePayloads>,
    pub option_a2_src: Option<PathBuf>,
}

struct WorkDirGuard(PathBuf);
impl Drop for WorkDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn run(args: &OemPromptArgs) -> Result<()> {
    ignore_sighup();
    let live_cmu = args.root == Path::new("/");
    if !is_dir_non_symlink(&args.usb_dir) {
        bail!("OEM_PROMPT_ABORT: missing or symlinked --usb-dir");
    }
    if live_cmu {
        #[cfg(unix)]
        // SAFETY: `getuid()` has no preconditions and always succeeds.
        if unsafe { libc::getuid() } != 0 {
            bail!("OEM_PROMPT_ABORT: requires UID 0 on live CMU");
        }
        if !is_live_usb_mount(&args.usb_dir) {
            bail!(
                "OEM_PROMPT_ABORT: refusing USB path outside /tmp/mnt/sd[a-d]1 ({})",
                args.usb_dir.display()
            );
        }
    }

    let _lock = args
        .lock_dir
        .as_ref()
        .filter(|d| is_dir_non_symlink(d))
        .map(|d| DirLock::adopt(d.clone()));

    let work_dir = match &args.work_dir {
        Some(d) if is_dir_non_symlink(d) => d.clone(),
        Some(_) => bail!("OEM_PROMPT_ABORT: invalid --work-dir"),
        None => {
            let d = PathBuf::from(format!("/tmp/mzd-oem-prompt.{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d)?;
            set_mode(&d, 0o700)?;
            d
        }
    };
    let _work_guard = WorkDirGuard(work_dir.clone());

    let mirror = live_cmu.then(|| PathBuf::from("/tmp/mzd-oem-prompt-last.log"));
    let mut log = UsbLog::new(args.usb_dir.clone(), live_cmu, args.no_remount, mirror);
    let bundle = discover_bundle(&args.usb_dir, &work_dir, live_cmu, &mut log)?;

    // Bind `tiny_http` first so `--port 0` populates the exact bound ephemeral port.
    let server = Arc::new(
        Server::http(("127.0.0.1", args.port))
            .map_err(|e| anyhow::anyhow!("bind 127.0.0.1:{}: {e}", args.port))?,
    );
    let actual_port = server
        .server_addr()
        .to_ip()
        .context("resolve bound tiny_http TCP port")?
        .port();

    let token = random_token_32hex()?;
    let cfg = PromptCfg {
        token: token.clone(),
        port: actual_port,
        os_name: bundle.os_label.clone(),
        allow_install: bundle.allow_install,
        mode: if bundle.resume_op.is_some() {
            "resume"
        } else {
            "usb"
        }
        .into(),
        resume_op: bundle.resume_op.map(|op| op.as_str().into()),
        resume_stage: bundle.resume_stage.map(|s| s.as_str().into()),
    };
    let state = Arc::new(Mutex::new(PromptState {
        token: token.clone(),
        cfg_json: serde_json::to_string(&cfg)?,
        usb_dir: args.usb_dir.clone(),
        work_dir: work_dir.clone(),
        root: args.root.clone(),
        allow_install: bundle.allow_install,
        rev_fail_closed: live_cmu,
        js_fetched: false,
        lifecycle: SessionLifecycle::Active,
        choice: None,
        error: None,
        error_ack: false,
    }));

    let handle = http::spawn_http_server(Arc::clone(&server), Arc::clone(&state));
    let choice = wait_for_opera_choice(
        args,
        actual_port,
        live_cmu,
        &bundle,
        &token,
        &state,
        &mut log,
    );
    let exec_res = actions::execute_choice(
        args, live_cmu, &work_dir, &bundle, &choice, &state, &mut log,
    );

    if let Ok(mut guard) = state.lock() {
        guard.lifecycle = SessionLifecycle::Closed;
    }
    server.unblock();
    let _ = handle.join();
    if live_cmu {
        ensure_data_persist_rw(
            Path::new("/proc/mounts"),
            Path::new("/tmp/mnt/data_persist"),
        );
    }
    exec_res
}

fn discover_bundle(
    usb_dir: &Path,
    work_dir: &Path,
    live_cmu: bool,
    log: &mut UsbLog,
) -> Result<BundleInfo> {
    let option_a2_src = ["option-a2-ffx00", "boot/option-a2-ffx00"]
        .iter()
        .map(|rel| usb_dir.join(rel))
        .find(|p| is_regular_non_symlink(p));
    let journal_path = usb_dir.join(RECOVERY_DIR_NAME).join(RECOVERY_JOURNAL_FILE);
    let journal = is_regular_non_symlink(&journal_path)
        .then(|| load_recovery_journal(&journal_path).ok())
        .flatten()
        .filter(|j| j.stage != RecoveryStage::Completed);

    let (mut resume_op, mut resume_stage) = (None, None);
    let (mut clean_name, mut os_label) = ("<unnamed>".to_string(), "<unnamed>".to_string());
    if let Some(j) = &journal {
        resume_op = Some(j.operation);
        resume_stage = Some(j.stage);
        clean_name = sanitize_label(&j.os_name, 48);
        os_label = clean_name.clone();
        log.log(format!(
            "OEM_RECOVERY_DETECTED: op={} stage={} os={os_label}",
            j.operation.as_str(),
            j.stage.as_str()
        ));
    }

    let mut two_stage = None;
    let need_manifest = resume_op.is_none() || resume_op == Some(RecoveryOperation::Install);
    let manifest_path = usb_dir.join("cmu-boot.toml");
    if need_manifest || is_regular_non_symlink(&manifest_path) {
        match stage_and_verify_carrier(usb_dir, work_dir, &manifest_path) {
            Ok(manifest) => {
                log.log("OEM_BUNDLE_VERIFY: PASS");
                if need_manifest {
                    clean_name = sanitize_label(&manifest.name, 32);
                    os_label = sanitize_label(&manifest.display_name(), 56);
                    log.log(format!("OEM_BUNDLE_LABEL: {os_label}"));
                }
                two_stage = extract_two_stage(usb_dir, &manifest);
            }
            Err(err) if need_manifest => {
                log.log(format!("OEM_PROMPT_ABORT: {err}"));
                return Err(err);
            }
            Err(err) => {
                log.log(format!("OEM_RESUME_CARRIER_VERIFY: SKIP ({err})"));
                let _ = fs::remove_file(work_dir.join("mzd-carrier"));
            }
        }
    }

    let ffx_ok = !live_cmu || Path::new("/dev/ffx00").exists();
    let allow_install = if let Some(op) = resume_op {
        if op == RecoveryOperation::Install && (two_stage.is_none() || !ffx_ok) {
            bail!("OEM_RESUME_ABORT: two_stage_payloads_required");
        }
        if op == RecoveryOperation::Uninstall && two_stage.is_none() && option_a2_src.is_none() {
            bail!("OEM_RESUME_ABORT: missing_option_a2_or_two_stage_payloads");
        }
        true
    } else {
        work_dir.join("mzd-carrier").is_file() && two_stage.is_some() && ffx_ok
    };

    Ok(BundleInfo {
        os_label,
        clean_name,
        resume_op,
        resume_stage,
        allow_install,
        two_stage,
        option_a2_src,
    })
}

fn stage_and_verify_carrier(
    usb_dir: &Path,
    work_dir: &Path,
    manifest_path: &Path,
) -> Result<LiveUsbManifest> {
    let raw = read_regular_bounded(manifest_path, MAX_MANIFEST_BYTES)
        .map_err(|e| anyhow::anyhow!("read manifest: {e}"))?;
    let manifest = parse_manifest(std::str::from_utf8(&raw).context("manifest non-UTF-8")?)
        .map_err(|e| anyhow::anyhow!("parse manifest: {e}"))?;

    let src = resolve_usb_carrier_bin(usb_dir).context("missing_carrier")?;
    let len = fs::symlink_metadata(&src)?.len();
    if len == 0 || len > MAX_CARRIER_BYTES {
        bail!("invalid_carrier_size={len}");
    }
    let staged = work_dir.join("mzd-carrier");
    copy_file_mode_0700(&src, &staged)?;

    let out = Command::new(&staged)
        .args(["verify", "--boot-dir"])
        .arg(usb_dir)
        .output()
        .context("spawn mzd-carrier verify")?;
    if !out.status.success() {
        bail!(
            "bundle_verify_failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(manifest)
}

fn extract_two_stage(usb_dir: &Path, m: &LiveUsbManifest) -> Option<TwoStagePayloads> {
    let (km, km_sha, s1, s2, s2_sha) = (
        m.kexec_module.as_ref()?,
        m.kexec_module_sha256.as_ref()?,
        m.stage1_bin.as_ref()?,
        m.stage2_overlay.as_ref()?,
        m.stage2_overlay_sha256.as_ref()?,
    );
    (is_regular_non_symlink(&usb_dir.join(km))
        && is_regular_non_symlink(&usb_dir.join(s1))
        && is_regular_non_symlink(&usb_dir.join(s2)))
    .then(|| TwoStagePayloads {
        kexec_module_rel: km.clone(),
        kexec_module_sha256: km_sha.to_hex(),
        stage2_overlay_rel: s2.clone(),
        stage2_overlay_sha256: s2_sha.to_hex(),
    })
}

fn sanitize_label(raw: &str, max_len: usize) -> String {
    let out: String = raw
        .trim()
        .chars()
        .filter(|&c| {
            (' '..='~').contains(&c)
                && !matches!(c, '"' | '\'' | '\\' | '`' | '$' | ';' | '|' | '&')
        })
        .take(max_len)
        .collect();
    if out.is_empty() {
        "<unnamed>".into()
    } else {
        out
    }
}

fn wait_for_opera_choice(
    args: &OemPromptArgs,
    port: u16,
    live_cmu: bool,
    bundle: &BundleInfo,
    token: &str,
    state: &Arc<Mutex<PromptState>>,
    log: &mut UsbLog,
) -> String {
    let dbus_sock = resolve_root_path(&args.root, "tmp/dbus_hmi_socket");
    let opera_wait_s = if live_cmu { 60 } else { 2 };
    let start = Instant::now();
    while !dbus_sock.exists() && start.elapsed() < Duration::from_secs(opera_wait_s) {
        if !usb_present(&args.usb_dir, bundle.resume_op.is_some()) {
            log.log("OEM_PROMPT_CLOSED: usb_unplugged_before_dbus");
            return "cancel".into();
        }
        thread::sleep(Duration::from_secs(1));
    }
    if !dbus_sock.exists() {
        log.log("OEM_PROMPT_ABORT: opera_dbus_socket_unavailable");
        return "cancel".into();
    }

    let js_nav = format!(
        "javascript:void(setTimeout(function(){{var old=document.getElementById('mzd-boot-oem-prompt');if(old&&old.parentNode)old.parentNode.removeChild(old);var s=document.createElement('script');s.id='mzd-boot-oem-prompt';s.src='http://127.0.0.1:{port}/prompt.js?t={token}';(document.head||document.body).appendChild(s);}},0))"
    );
    let (mut nav_ok, mut attempts, nav_start) = (false, 0u32, Instant::now());
    while nav_start.elapsed() < Duration::from_secs(opera_wait_s) {
        if !usb_present(&args.usb_dir, bundle.resume_op.is_some()) {
            return "cancel".into();
        }
        attempts += 1;
        let sent = Command::new("/usr/bin/dbus-send")
            .arg(format!("--address=unix:path={}", dbus_sock.display()))
            .args([
                "--type=method_call",
                "--print-reply",
                "--reply-timeout=3000",
                "--dest=com.jci.OPERA_IHU_PRIMARY",
                "/com/jci/OPERA_IHU_PRIMARY",
                "com.jci.opera_IHU_PRIMARY.Navigate",
                &format!("string:{js_nav}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if sent {
            let deadline = Instant::now() + Duration::from_secs(if live_cmu { 4 } else { 1 });
            while Instant::now() < deadline {
                if state
                    .lock()
                    .is_ok_and(|s| s.js_fetched || s.choice.is_some())
                {
                    nav_ok = true;
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if nav_ok {
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    if !nav_ok {
        log.log(format!(
            "OEM_PROMPT_ABORT: opera_navigate_failed attempts={attempts}"
        ));
        return "cancel".into();
    }
    log.log(format!(
        "OEM_PROMPT_SHOWN: label={} port={port} attempts={attempts}",
        bundle.os_label
    ));

    let wait_start = Instant::now();
    while wait_start.elapsed() < Duration::from_secs(args.timeout_s) {
        if let Ok(s) = state.lock()
            && let Some(c) = &s.choice
        {
            let chosen = c.clone();
            log.log(format!("OEM_PROMPT_CHOICE: {chosen}"));
            return chosen;
        }
        if !usb_present(&args.usb_dir, bundle.resume_op.is_some()) {
            log.log("OEM_PROMPT_CLOSED: usb_unplugged");
            return "cancel".into();
        }
        thread::sleep(Duration::from_millis(250));
    }
    "cancel".into()
}

fn usb_present(usb_dir: &Path, resume: bool) -> bool {
    let probe = if resume {
        usb_dir.join(RECOVERY_DIR_NAME).join(RECOVERY_JOURNAL_FILE)
    } else {
        usb_dir.join("cmu-boot.toml")
    };
    is_dir_non_symlink(usb_dir) && is_regular_non_symlink(&probe)
}

pub(super) fn report_error(
    state: &Arc<Mutex<PromptState>>,
    live_cmu: bool,
    code: i32,
    title: &str,
    msg: &str,
) {
    if let Ok(mut st) = state.lock() {
        st.error = Some(PromptError {
            code: code.to_string(),
            title: title.to_string(),
            message: msg.to_string(),
        });
    }
    if live_cmu {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if state.lock().is_ok_and(|s| s.error_ack) {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}
