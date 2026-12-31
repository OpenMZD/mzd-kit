// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal ARMv7 PID-1 entrypoint (`mzd-init`) with tiny direct worker subcommands.

use mzd_init::hardware::{
    CameraPipelineMode, DEFAULT_CAM_MODE_FILE, DEFAULT_GPIO_ROOT, apply_irq_affinity,
    configure_camera_pipeline, discover_imx_drm_node, init_alsa_mixer, init_cold_gpio_safety,
    spawn_early_wdi_kicker, tune_early_sysctls,
};
use mzd_init::mounts::{mount_early_filesystems, mount_p4_persist, promote_p4_rw};
use mzd_init::services::{GuestManifest, ServiceManifest, TemplateVars};
use mzd_init::supervisor::{RestartPolicy, ServiceSpec, Supervisor, SupervisorCmd};
use mzd_init::util::{
    BootCmdline, CmdlineOverride, RUN_INIT_DIR, RUN_MZD_DIR, boot_stage, ensure_dir, is_exec,
    is_regular, read_file, read_first_line, run_capture, run_quiet, sync_all_fs, validate_posix_tz,
    write_atomic,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Sender};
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
            if is_exec(boot)
                && run_quiet(boot, &["mzb1", "read"])
                && run_quiet(boot, &["mzb1", "settle"])
            {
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

fn run_pid1() {
    mount_early_filesystems();
    tune_early_sysctls(Path::new("/proc"), Path::new("/sys"));
    boot_stage("init_start");
    let cmd = BootCmdline::from_file(Path::new("/proc/cmdline"));
    init_cold_gpio_safety(Path::new(DEFAULT_GPIO_ROOT), 500);
    spawn_early_wdi_kicker(
        PathBuf::from(DEFAULT_GPIO_ROOT),
        Path::new(RUN_MZD_DIR).join("healthy"),
    );

    let (p4_active, deferred_rw) = mount_p4_persist(cmd.live_usb);
    let drm = discover_imx_drm_node(Path::new("/sys/class/drm"), Path::new("/dev/dri"));
    let stock = ["/boot/stock-3.0.35.toob", "/run/mzd-boot/stock-3.0.35.toob"]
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

    let guest = GuestManifest::load(Path::new("/etc/mzd/guest.toml"));
    let launch_mzdd = cmd.should_launch_mzdd(
        Path::new("/etc/mzd/mzdd-disabled"),
        guest.as_ref().is_none_or(GuestManifest::wants_mzdd),
    );
    let vdic = match cmd.cam_vdic {
        CmdlineOverride::ForceOn => "1",
        CmdlineOverride::ForceOff => "0",
        CmdlineOverride::Default if launch_mzdd && p4_active && is_exec(Path::new("/bin/mzdd")) => {
            if run_capture(Path::new("/bin/mzdd"), &["--camera-boot-mode"])
                .is_some_and(|s| s.contains("MZD_CAM_VDIC=1"))
            {
                "1"
            } else {
                "0"
            }
        }
        CmdlineOverride::Default => "0",
    };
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
        ("MESA_SHADER_CACHE_DIR", "/var/cache/mesa-shader-cache"),
        ("MESA_SHADER_CACHE_MAX_SIZE", "32M"),
        ("XDG_CACHE_HOME", "/tmp"),
        ("MZD_GUEST_LOG_DIR", "/tmp/mzd-guest-logs"),
        ("MZD_CAM_VDIC", vdic),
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
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("mzd-boot".into())
        .spawn(move || orchestrate(tx, plan));
    Supervisor::new(PathBuf::from("/proc"), PathBuf::from("/bin/mzd-carrier"))
        .run_loop(rx, std::process::id() == 1);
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
        tx: &Sender<SupervisorCmd>,
        name: &str,
        exec: &str,
        args: &[&str],
        log: Option<&str>,
        nice: i32,
    ) {
        if !is_exec(Path::new(exec)) {
            return;
        }
        let _ = tx.send(SupervisorCmd::AddAndStart(ServiceSpec {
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
        tx: &Sender<SupervisorCmd>,
        name: &str,
        exec: &str,
        args: &[&str],
        log: Option<&str>,
    ) {
        if !is_exec(Path::new(exec)) {
            return;
        }
        let _ = tx.send(SupervisorCmd::AddAndStart(ServiceSpec {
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

fn orchestrate(tx: Sender<SupervisorCmd>, p: BootPlan) {
    if p.launch_mzdd {
        let stock_str = p.stock.as_ref().map(|s| s.to_string_lossy().into_owned());
        let args: Vec<&str> = stock_str
            .as_deref()
            .map_or(vec![], |s| vec!["--stock-backup", s]);
        p.daemon(&tx, "mzdd", "/bin/mzdd", &args, Some("/tmp/mzdd.log"), 0);
    }
    p.daemon(
        &tx,
        "mzd-vpu",
        "/bin/mzd-vpu",
        &[],
        Some("/tmp/mzd-vpu.log"),
        10,
    );
    p.oneshot(
        &tx,
        "camera-pipeline",
        "/init",
        &["camera-pipeline"],
        Some("/tmp/camera-pipe.log"),
    );
    if p.early_radio {
        p.daemon(
            &tx,
            "dbus",
            "/usr/bin/dbus-daemon",
            &["--system", "--nofork", "--nopidfile"],
            Some("/tmp/dbus.log"),
            0,
        );
        p.oneshot(
            &tx,
            "mzd-net-boot",
            "/usr/sbin/mzd-net",
            &["boot"],
            Some("/tmp/mzd-net.log"),
        );
    }

    // Wait briefly for camera media-ctl pipeline so mzd-cam never opens /dev/video6 mid-reset.
    wait_for(500, 10, || is_regular(Path::new(DEFAULT_CAM_MODE_FILE)));
    p.daemon(
        &tx,
        "mzd-cam",
        "/bin/mzd-cam",
        &[],
        Some("/tmp/mzd-cam.log"),
        10,
    );

    if p.launch_mzdd {
        wait_for(200, 10, || {
            Path::new("/run/mzd/state.shm").exists() && Path::new("/run/mzd/hal.sock").exists()
        });
    }
    spawn_guest(&tx, &p.env, p.guest.as_ref());

    wait_for(2_300, 20, || {
        is_regular(Path::new("/run/mzd/reverse-early"))
            || is_regular(Path::new("/run/mzd/guest-warmed"))
    });
    let _ = write_atomic(
        &Path::new(RUN_INIT_DIR).join("guest-warmed-done"),
        b"1\n",
        0o644,
    );
    let _ = tx.send(SupervisorCmd::PromoteNice0("mzd-cam".into()));
    let _ = tx.send(SupervisorCmd::PromoteNice0("mzd-vpu".into()));
    start_post_frame1(&tx, p);
}

fn start_post_frame1(tx: &Sender<SupervisorCmd>, p: BootPlan) {
    if p.deferred_rw {
        let _ = promote_p4_rw();
    }
    if !p.p4_active {
        p.oneshot(
            tx,
            "mzd-persist-restore",
            "/bin/mzd-persist",
            &["restore", "--wifi-psk-out", "/run/mzd-init/wifi-psk"],
            Some("/tmp/mzd-persist.log"),
        );
    }
    if !p.early_radio {
        p.daemon(
            tx,
            "dbus",
            "/usr/bin/dbus-daemon",
            &["--system", "--nofork", "--nopidfile"],
            Some("/tmp/dbus.log"),
            0,
        );
        p.oneshot(
            tx,
            "mzd-net-boot",
            "/usr/sbin/mzd-net",
            &["boot"],
            Some("/tmp/mzd-net.log"),
        );
    }
    // Wait for mzd-net to program deterministic WL1285Q BD_ADDR before bluetoothd claims hci0.
    wait_for(8_000, 25, || {
        is_regular(&Path::new(RUN_INIT_DIR).join("bt-addr-ready"))
    });
    p.daemon(
        tx,
        "bluetoothd",
        "/usr/libexec/bluetooth/bluetoothd",
        &["-n", "--compat"],
        Some("/tmp/bluetoothd.log"),
        0,
    );

    if !p.services.is_empty() {
        wait_for(6_000, 50, || {
            is_regular(&Path::new(RUN_INIT_DIR).join("wifi-psk"))
                && is_regular(&Path::new(RUN_INIT_DIR).join("bt-alias"))
        });
    }
    let vars = TemplateVars::from_runtime(
        Path::new(RUN_INIT_DIR),
        Path::new("/sys/class/net/wlan0/address"),
    );
    for svc in &p.services {
        if let Some(exec) = svc.resolve_exec(Path::new("/")) {
            let _ = svc.prepare_dirs(Path::new("/"));
            let (args, mut env) = svc.render_launch(&vars);
            env.extend(p.env.iter().cloned());
            let _ = tx.send(SupervisorCmd::AddAndStart(ServiceSpec {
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
    p.oneshot(tx, "boot-alsa", "/init", &["boot-alsa"], None);
    p.oneshot(tx, "settle-boot", "/init", &["settle-boot"], None);
    apply_irq_affinity(Path::new("/proc"));
    p.daemon(
        tx,
        "mzd-diag",
        "/usr/sbin/mzd-diag",
        &["--auto-scan"],
        Some("/tmp/mzd-diag.log"),
        5,
    );
    if Path::new("/dev/console").exists() && is_exec(Path::new("/bin/sh")) {
        let _ = tx.send(SupervisorCmd::AddAndStart(ServiceSpec {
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

fn spawn_guest(
    tx: &Sender<SupervisorCmd>,
    base_env: &[(String, String)],
    guest: Option<&GuestManifest>,
) {
    let mut env = base_env.to_vec();
    let (exec, args) = if let Some(m) = guest
        && let Some(ref ep) = m.guest.entrypoint
        && is_exec(Path::new(ep))
    {
        let gdir = format!("/var/lib/mzd/guest/{}", m.guest.id);
        let _ = ensure_dir(Path::new(&gdir), 0o700, true);
        env.extend([
            ("MZD_GUEST_ID".into(), m.guest.id.clone()),
            ("MZD_GUEST_DIR".into(), gdir),
            ("MZD_RUN_DIR".into(), RUN_MZD_DIR.into()),
        ]);
        (PathBuf::from(ep), m.guest.args.clone())
    } else if is_exec(Path::new("/bin/mzd-guest")) {
        (PathBuf::from("/bin/mzd-guest"), vec![])
    } else {
        return;
    };
    let _ = tx.send(SupervisorCmd::AddAndStart(ServiceSpec {
        name: "mzd-guest".into(),
        exec,
        args,
        env,
        log_file: Some(PathBuf::from("/tmp/mzd-guest.log")),
        max_log_bytes: 4 * 1024 * 1024,
        restart: RestartPolicy::Always,
        nice: 0,
        crash_rescue_stock: None,
        console_tty: None,
    }));
}
