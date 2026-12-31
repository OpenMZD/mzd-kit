// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal ARMv7 PID-1 entrypoint (`mzd-init`) with tiny direct worker subcommands.

use mzd_init::hardware::{
    CameraPipelineMode, DEFAULT_CAM_MODE_FILE, DEFAULT_GPIO_ROOT, apply_irq_affinity,
    bring_up_loopback, configure_camera_pipeline, discover_imx_drm_node, init_alsa_mixer,
    init_cold_gpio_safety, parse_camera_boot_mode_token, reprobe_early_usb_wifi,
    spawn_early_wdi_kicker, tune_early_sysctls,
};
use mzd_init::mounts::{
    SHADER_MAX_BYTES, SHADER_PERSIST_DIR, SHADER_TMPFS_DIR, mount_early_filesystems,
    mount_p4_persist, promote_p4_rw, stage_mesa_shader_cache, sync_mesa_shader_cache,
};
use mzd_init::services::{GuestManifest, ServiceManifest, TemplateVars};
use mzd_init::supervisor::{
    RestartPolicy, ServiceSpec, Supervisor, SupervisorCmd, SupervisorHandle, create_wakeup_channel,
};
use mzd_init::util::{
    BootCmdline, CmdlineOverride, RUN_BOOT_DIR, RUN_INIT_DIR, RUN_MZD_DIR, boot_stage, ensure_dir,
    init_log, is_exec, is_regular, read_file, read_first_line, run_capture, run_quiet, sync_all_fs,
    validate_posix_tz, write_atomic,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("camera-pipeline") => {
            let mode = match args
                .windows(2)
                .find(|w| w[0] == "--mode")
                .map(|w| w[1].as_str())
            {
                Some("vdic") => CameraPipelineMode::Vdic,
                Some("weave") => CameraPipelineMode::Weave,
                _ => CameraPipelineMode::Auto,
            };
            let vdic = std::env::var("MZD_CAM_VDIC").ok().as_deref() == Some("1");
            match configure_camera_pipeline(
                mode,
                vdic,
                Path::new("/usr/bin/media-ctl"),
                Path::new(DEFAULT_CAM_MODE_FILE),
            ) {
                Ok(_) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        Some("boot-alsa") => {
            init_alsa_mixer();
            ExitCode::SUCCESS
        }
        Some("boot-shader-sync") => {
            for delay in [8u64, 22] {
                thread::sleep(Duration::from_secs(delay));
                if is_regular(&Path::new(RUN_INIT_DIR).join("p4-rw-ready")) {
                    let _ = sync_mesa_shader_cache(
                        Path::new(SHADER_TMPFS_DIR),
                        Path::new(SHADER_PERSIST_DIR),
                        SHADER_MAX_BYTES,
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Some("settle-boot") => cmd_settle_boot(),
        Some("--version" | "-V") => {
            println!("mzd-init {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            run_pid1();
            ExitCode::SUCCESS
        }
    }
}

fn cmd_settle_boot() -> ExitCode {
    if BootCmdline::from_file(Path::new("/proc/cmdline")).live_usb {
        return ExitCode::SUCCESS;
    }
    let health = Path::new(RUN_MZD_DIR).join("healthy");
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Ok(b) = read_file(&health, 4096)
            && String::from_utf8_lossy(&b)
                .lines()
                .any(|l| matches!(l.trim(), "ready" | "status=healthy"))
        {
            let boot = Path::new("/bin/mzd-boot");
            if is_exec(boot) && run_quiet(boot, &["mzb1", "read"]) {
                if !run_quiet(boot, &["mzb1", "settle"]) {
                    return ExitCode::FAILURE;
                }
                sync_all_fs();
                let _ = write_atomic(&Path::new(RUN_INIT_DIR).join("settled"), b"mzb1\n", 0o644);
                boot_stage("path_a_boot_settled");
            }
            return ExitCode::SUCCESS;
        }
        thread::sleep(Duration::from_millis(250));
    }
    ExitCode::FAILURE
}

/// Resolve `(MZD_CAM_VDIC, MZD_CAM_BOOT_PREFERENCE, MZD_CAM_ACCESS)` from cmdline and `mzdd`.
fn resolve_camera_boot_env(
    cam_vdic: CmdlineOverride,
    launch_mzdd: bool,
    p4_active: bool,
) -> (&'static str, &'static str, &'static str) {
    match cam_vdic {
        CmdlineOverride::ForceOn => ("1", "progressive", "override"),
        CmdlineOverride::ForceOff => ("0", "standard", "override"),
        CmdlineOverride::Default if launch_mzdd && p4_active && is_exec(Path::new("/bin/mzdd")) => {
            let tok =
                run_capture(Path::new("/bin/mzdd"), &["--camera-boot-mode"]).unwrap_or_default();
            let (vdic, pref) = parse_camera_boot_mode_token(&tok);
            (vdic, pref, "persistent")
        }
        CmdlineOverride::Default => ("0", "standard", "volatile"),
    }
}

fn run_pid1() {
    mount_early_filesystems();
    tune_early_sysctls(Path::new("/proc"), Path::new("/sys"));
    if let Err(e) = bring_up_loopback() {
        init_log(&format!("WARN: bring_up_loopback failed: {e}"));
    }
    boot_stage("init_start");
    let cmd = BootCmdline::from_file(Path::new("/proc/cmdline"));
    init_cold_gpio_safety(Path::new(DEFAULT_GPIO_ROOT), 500);
    spawn_early_wdi_kicker(
        PathBuf::from(DEFAULT_GPIO_ROOT),
        Path::new(RUN_MZD_DIR).join("healthy"),
    );
    let _ = thread::Builder::new()
        .name("mzd-usb-wifi".into())
        .spawn(|| {
            reprobe_early_usb_wifi(
                Path::new("/sys/bus/usb"),
                &Path::new(RUN_BOOT_DIR).join("p3-booted"),
            )
        });

    let (p4_active, deferred_rw) = mount_p4_persist(cmd.live_usb);
    if p4_active {
        let _ = stage_mesa_shader_cache(
            Path::new(SHADER_PERSIST_DIR),
            Path::new(SHADER_TMPFS_DIR),
            SHADER_MAX_BYTES,
        );
    }
    let drm = discover_imx_drm_node(Path::new("/sys/class/drm"), Path::new("/dev/dri"));
    let stock = [
        "/lib/stock/ffx00-stock.bin",
        "/run/mzd-boot/ffx00-stock.bin",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| is_regular(p));
    let tz = cmd
        .tz_cmdline
        .clone()
        .or_else(|| {
            read_first_line(
                Path::new("/mnt/p3-persist/mzd-boot/persist/init/timezone"),
                128,
            )
            .filter(|t| validate_posix_tz(t))
        })
        .unwrap_or_else(|| "UTC0".into());
    // Publish /run/mzd-init/timezone (target of /etc/TZ symlink).
    let _ = write_atomic(
        &Path::new(RUN_INIT_DIR).join("timezone"),
        format!("{tz}\n").as_bytes(),
        0o644,
    );

    let guest = GuestManifest::load(Path::new("/etc/mzd/guest.toml"));
    let launch_mzdd = cmd.should_launch_mzdd(
        Path::new("/etc/mzd/mzdd-disabled"),
        guest.as_ref().is_none_or(GuestManifest::wants_mzdd),
    );
    let (cam_vdic, cam_pref, cam_access) =
        resolve_camera_boot_env(cmd.cam_vdic, launch_mzdd, p4_active);
    let mut env: Vec<(String, String)> = [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        (
            "LD_LIBRARY_PATH",
            "/usr/lib:/usr/lib/arm-linux-gnueabihf:/lib/arm-linux-gnueabihf",
        ),
        ("LIBGL_DRIVERS_PATH", "/usr/lib/arm-linux-gnueabihf/dri"),
        ("MESA_SHADER_CACHE_DIR", SHADER_TMPFS_DIR),
        ("MESA_SHADER_CACHE_MAX_SIZE", "32M"),
        ("XDG_CACHE_HOME", "/tmp"),
        ("MZD_GUEST_LOG_DIR", "/tmp/mzd-guest-logs"),
        ("MZD_CAM_VDIC", cam_vdic),
        ("MZD_CAM_BOOT_PREFERENCE", cam_pref),
        ("MZD_CAM_ACCESS", cam_access),
        ("MZD_LIVE_USB_BOOT", if cmd.live_usb { "1" } else { "0" }),
        (
            "MZD_CAMERA_DIAGNOSTICS",
            if cmd.camera_diagnostics { "1" } else { "0" },
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    env.push(("TZ".into(), tz));
    if let Some(d) = drm {
        env.push(("MZD_DRM_DEVICE".into(), d.to_string_lossy().into_owned()));
    }

    let services = ServiceManifest::load_dir(Path::new("/etc/mzd/services.d"));
    let early_radio = p4_active
        && services.iter().any(|s| s.early_radio.enabled)
        && is_exec(Path::new("/usr/sbin/mzd-net"))
        && run_quiet(Path::new("/usr/sbin/mzd-net"), &["check-early-radio"]);

    let plan = BootPlan {
        env,
        guest,
        services,
        stock,
        launch_mzdd,
        p4_active,
        deferred_rw,
        early_radio,
    };
    let (handle, rx, wake_rd, wake_wr) = create_wakeup_channel();
    let _ = thread::Builder::new()
        .name("mzd-boot".into())
        .spawn(move || orchestrate(handle, plan));
    Supervisor::new(PathBuf::from("/proc"), PathBuf::from("/bin/mzd-carrier")).run_loop(
        rx,
        wake_rd,
        wake_wr,
        std::process::id() == 1,
    );
}

struct BootPlan {
    env: Vec<(String, String)>,
    guest: Option<GuestManifest>,
    services: Vec<ServiceManifest>,
    stock: Option<PathBuf>,
    launch_mzdd: bool,
    p4_active: bool,
    deferred_rw: bool,
    early_radio: bool,
}

impl BootPlan {
    fn daemon(
        &self,
        sup: &SupervisorHandle,
        name: &str,
        exec: &str,
        args: &[&str],
        log: Option<&str>,
        nice: i32,
    ) {
        if !is_exec(Path::new(exec)) {
            return;
        }
        sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
            name: name.into(),
            exec: PathBuf::from(exec),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: self.env.clone(),
            log_file: log.map(PathBuf::from),
            max_log_bytes: 4 * 1024 * 1024,
            restart: RestartPolicy::Always,
            nice,
            crash_rescue_stock: (name == "mzdd").then(|| self.stock.clone()).flatten(),
            console_tty: None,
        }));
    }

    fn oneshot(
        &self,
        sup: &SupervisorHandle,
        name: &str,
        exec: &str,
        args: &[&str],
        log: Option<&str>,
    ) {
        if !is_exec(Path::new(exec)) {
            return;
        }
        sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
            name: name.into(),
            exec: PathBuf::from(exec),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: self.env.clone(),
            log_file: log.map(PathBuf::from),
            max_log_bytes: 4 * 1024 * 1024,
            restart: RestartPolicy::OneShot,
            nice: 0,
            crash_rescue_stock: None,
            console_tty: None,
        }));
    }
}

fn wait_for(timeout_ms: u64, step_ms: u64, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < end && !cond() {
        thread::sleep(Duration::from_millis(step_ms));
    }
}

fn orchestrate(sup: SupervisorHandle, p: BootPlan) {
    if p.launch_mzdd {
        let stock_str = p.stock.as_ref().map(|s| s.to_string_lossy().into_owned());
        let args: Vec<&str> = stock_str
            .as_deref()
            .map_or(vec![], |s| vec!["--stock-backup", s]);
        p.daemon(&sup, "mzdd", "/bin/mzdd", &args, Some("/tmp/mzdd.log"), 0);
    }
    p.daemon(
        &sup,
        "mzd-vpu",
        "/usr/bin/mzd-vpu",
        &[],
        Some("/tmp/vpu-daemon.log"),
        10,
    );
    // Run camera-pipeline asynchronously so Frame-1 Guest launch is never blocked by media-ctl.
    p.oneshot(
        &sup,
        "camera-pipeline",
        "/init",
        &["camera-pipeline"],
        Some("/tmp/camera-pipe.log"),
    );
    let cam_sup = sup.clone();
    let cam_env = p.env.clone();
    let _ = thread::Builder::new()
        .name("mzd-cam-start".into())
        .spawn(move || {
            wait_for(1_500, 10, || is_regular(Path::new(DEFAULT_CAM_MODE_FILE)));
            if is_exec(Path::new("/usr/bin/mzd-cam")) {
                cam_sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
                    name: "mzd-cam".into(),
                    exec: PathBuf::from("/usr/bin/mzd-cam"),
                    args: vec![],
                    env: cam_env,
                    log_file: Some(PathBuf::from("/tmp/v4l2_cam.log")),
                    max_log_bytes: 4 * 1024 * 1024,
                    restart: RestartPolicy::Always,
                    nice: 10,
                    crash_rescue_stock: None,
                    console_tty: None,
                }));
            }
        });

    if p.early_radio {
        p.daemon(
            &sup,
            "dbus",
            "/usr/bin/dbus-daemon",
            &["--system", "--nofork", "--nopidfile"],
            Some("/tmp/dbus.log"),
            0,
        );
        p.oneshot(
            &sup,
            "mzd-net-boot",
            "/usr/sbin/mzd-net",
            &["boot"],
            Some("/tmp/mzd-net.log"),
        );
    }

    if p.launch_mzdd {
        wait_for(200, 10, || {
            Path::new("/run/mzd/state.shm").exists() && Path::new("/run/mzd/hal.sock").exists()
        });
    }
    spawn_guest(&sup, &p);

    wait_for(2_300, 20, || {
        is_regular(Path::new("/run/mzd/reverse-early"))
            || is_regular(Path::new("/run/mzd/guest-warmed"))
    });
    let _ = write_atomic(
        &Path::new(RUN_INIT_DIR).join("guest-warmed-done"),
        b"1\n",
        0o644,
    );
    sup.send(SupervisorCmd::PromoteNice0("mzd-cam".into()));
    sup.send(SupervisorCmd::PromoteNice0("mzd-vpu".into()));
    start_post_frame1(&sup, p);
}

fn start_post_frame1(sup: &SupervisorHandle, p: BootPlan) {
    if p.deferred_rw && promote_p4_rw() {
        p.oneshot(
            sup,
            "mzd-lease-post-rw",
            "/usr/sbin/mzd-net",
            &["post-rw-sync"],
            None,
        );
    }
    if p.p4_active {
        p.oneshot(
            sup,
            "boot-shader-sync",
            "/init",
            &["boot-shader-sync"],
            None,
        );
    } else {
        p.oneshot(
            sup,
            "mzd-persist-restore",
            "/usr/bin/mzd-persist",
            &["restore", "--wifi-psk-out", "/run/mzd-init/wifi-psk"],
            Some("/tmp/mzd-persist.log"),
        );
    }
    if !p.early_radio {
        p.daemon(
            sup,
            "dbus",
            "/usr/bin/dbus-daemon",
            &["--system", "--nofork", "--nopidfile"],
            Some("/tmp/dbus.log"),
            0,
        );
        p.oneshot(
            sup,
            "mzd-net-boot",
            "/usr/sbin/mzd-net",
            &["boot"],
            Some("/tmp/mzd-net.log"),
        );
    }
    wait_for(8_000, 25, || {
        is_regular(&Path::new(RUN_INIT_DIR).join("bt-addr-ready"))
            && Path::new("/run/dbus/system_bus_socket").exists()
    });
    p.daemon(
        sup,
        "bluetoothd",
        "/usr/libexec/bluetooth/bluetoothd",
        &["-n"],
        Some("/tmp/bluetoothd.log"),
        0,
    );

    spawn_declarative_services(sup, &p);
    p.oneshot(sup, "boot-alsa", "/init", &["boot-alsa"], None);
    p.oneshot(
        sup,
        "settle-boot",
        "/init",
        &["settle-boot"],
        Some("/tmp/boot-settle.log"),
    );
    apply_irq_affinity(Path::new("/proc"));
    p.daemon(
        sup,
        "mzd-diag",
        "/usr/sbin/mzd-diag",
        &["--auto-scan"],
        Some("/tmp/drive-diag.log"),
        5,
    );
    if Path::new("/dev/console").exists() && is_exec(Path::new("/bin/sh")) {
        sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
            name: "console".into(),
            exec: PathBuf::from("/bin/sh"),
            args: vec!["-l".into()],
            env: p.env,
            log_file: None,
            max_log_bytes: 0,
            restart: RestartPolicy::Always,
            nice: 0,
            crash_rescue_stock: None,
            console_tty: Some(PathBuf::from("/dev/console")),
        }));
    }
}

fn spawn_declarative_services(sup: &SupervisorHandle, p: &BootPlan) {
    if p.services.is_empty() {
        return;
    }
    let run_init = Path::new(RUN_INIT_DIR);
    let wlan_addr = Path::new("/sys/class/net/wlan0/address");
    wait_for(8_000, 50, || {
        is_regular(&run_init.join("wifi-ap-ready"))
            && p.services
                .iter()
                .all(|s| s.wait_for_ready(run_init, wlan_addr))
    });
    let vars = TemplateVars::from_runtime(run_init, wlan_addr);
    for svc in &p.services {
        if let Some(exec) = svc.resolve_exec(Path::new("/")) {
            let _ = svc.prepare_dirs(Path::new("/"));
            let (args, svc_env) = svc.render_launch(&vars);
            let mut env = p.env.clone();
            env.extend(svc_env);
            sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
                name: svc.service.name.clone(),
                exec,
                args,
                env,
                log_file: svc.service.log_file.as_ref().map(PathBuf::from),
                max_log_bytes: svc.service.max_log_bytes.unwrap_or(4 * 1024 * 1024),
                restart: if svc.service.restart.as_deref() == Some("oneshot") {
                    RestartPolicy::OneShot
                } else {
                    RestartPolicy::Always
                },
                nice: svc.service.nice.unwrap_or(0),
                crash_rescue_stock: None,
                console_tty: None,
            }));
        }
    }
}

fn spawn_guest(sup: &SupervisorHandle, p: &BootPlan) {
    let mut env = p.env.clone();
    let mut args = Vec::new();
    let exec = if let Some(ref m) = p.guest {
        let gdir = format!("/var/lib/mzd/guest/{}", m.guest.id);
        let _ = ensure_dir(Path::new(&gdir), 0o700, true);
        env.extend([
            ("MZD_GUEST_ID".into(), m.guest.id.clone()),
            ("MZD_GUEST_DIR".into(), gdir),
            ("MZD_RUN_DIR".into(), RUN_MZD_DIR.into()),
        ]);
        args.clone_from(&m.guest.args);
        if let Some(ref ep) = m.guest.entrypoint
            && is_exec(Path::new(ep))
        {
            PathBuf::from(ep)
        } else if is_exec(Path::new("/bin/mzd-guest")) {
            PathBuf::from("/bin/mzd-guest")
        } else {
            return;
        }
    } else if is_exec(Path::new("/bin/mzd-guest")) {
        PathBuf::from("/bin/mzd-guest")
    } else {
        return;
    };
    sup.send(SupervisorCmd::AddAndStart(ServiceSpec {
        name: "mzd-guest".into(),
        exec,
        args,
        env,
        log_file: Some(PathBuf::from("/tmp/mzd-guest.log")),
        max_log_bytes: 4 * 1024 * 1024,
        restart: RestartPolicy::Always,
        nice: -5,
        crash_rescue_stock: (!p.launch_mzdd).then(|| p.stock.clone()).flatten(),
        console_tty: None,
    }));
}
