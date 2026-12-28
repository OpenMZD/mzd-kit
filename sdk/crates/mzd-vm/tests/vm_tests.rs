// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests proving 1:1 canonical `mzd-protocol` (`PROTOCOL_V1`) parity between
//! `mzd-vm`, `mzd-check`, and `mzdctl` (exact `CarKey` / `InputPhase` wire codes, Cortex-A9
//! Docker cgroups, singular `/var/lib/mzd/guest/<id>`, and guest environment contract).

use mzd_check::runtime::{LiveCheckOptions, run_live_checks};
use mzd_protocol::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_FILE, CAM_SHM_MAGIC, CAM_SHM_PROVIDER_MZD_CAM,
    CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING,
    CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_SLOT0_OFFSET, CAM_SHM_TOTAL_BYTES, CameraSignalState,
    CarKey, DISPLAY_SHM_FILE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
    DisplayShmGuest, DisplayShmHost, GUEST_CAP_REVERSE_RENDER, HAL_SOCK_FILE, HalClient,
    HalCommand, HalEvent, HalFrame, INPUT_SOCK_FILE, InputClient, InputKind, InputPhase, MzdFlags,
    MzdInputEvent, STATE_SHM_FILE, StateShmReader, endpoint_path,
};
use mzd_vm::cam_shm::{CAM_SHM_SIM_H, CAM_SHM_SIM_W, xrgb8888_to_rgb565};
use mzd_vm::docker::{DockerRunSpec, build_docker_args, validate_container_name};
use mzd_vm::inject::{parse_script, run_actions};
use mzd_vm::render::{FrameSource, capture_screenshot};
use mzd_vm::sim_server::{CAM_SHM_POST_REVERSE_COAST_MS, SimServerHandle};
use mzd_vm::{
    GuiLaunchPlan, VmAmpProfile, VmConfig, VmMode, plan_gui_launch, read_state_summary, run_vm,
};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mzd-vm-test-{}-{}-{n}", std::process::id(), label));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir temp");
    dir
}

fn recv_input_timeout(cli: &mut InputClient, timeout_ms: u64) -> MzdInputEvent {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if let Some(ev) = cli.try_recv().expect("try_recv input") {
            return ev;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out waiting for input event on input.sock");
}

#[test]
fn mzd_check_live_conformance_passes_against_mzd_vm() {
    let run_dir = temp_dir("live-check");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");

    fs::write(run_dir.join("healthy"), b"ready\n").expect("write healthy");

    let max_shm_ns = if cfg!(debug_assertions) {
        2500.0
    } else {
        250.0
    };
    let opts = LiveCheckOptions {
        run_dir: run_dir.clone(),
        max_shm_ns,
        require_healthy: true,
        test_sim_interlocks: true,
        timeout_ms: 2000,
    };
    let report = run_live_checks(&opts);
    assert!(
        report.is_ok(),
        "mzd-check live failed against mzd-vm: {:?}\npassed: {:?}",
        report.failures,
        report.passed
    );
    assert!(report.healthy_present);
    assert!(
        report.input_rtt_us.is_some(),
        "expected measured input.sock round-trip latency"
    );
    assert!(
        report.shm_ns_per_read <= max_shm_ns,
        "unexpectedly slow shm read: {:.1} ns",
        report.shm_ns_per_read
    );

    let summary = read_state_summary(&run_dir).expect("summary");
    assert!(summary.contains("HEALTHY=yes"), "summary={summary}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn mzdctl_cli_interoperates_1_to_1_with_mzd_vm_wire_protocol() {
    let run_dir = temp_dir("mzdctl-interop");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");
    let rd = run_dir.to_string_lossy().to_string();

    let run_ctl = |extra: &[&str]| -> (u8, String, String) {
        let mut args = vec!["--run-dir".to_string(), rd.clone()];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = mzdctl::run_from_args(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    };

    // 1. status over state.shm
    let (c, out, err) = run_ctl(&["status"]);
    assert_eq!(c, 0, "mzdctl status failed: {err}");
    assert!(out.contains("volume"), "status={out}");

    // 2. vol 35
    let (c, _, err) = run_ctl(&["vol", "35"]);
    assert_eq!(c, 0, "mzdctl vol 35 failed: {err}");

    // 3. theme night MUST set NIGHT_MODE, theme day (NightModePolicy::Day=1) MUST clear it!
    let (c, _, err) = run_ctl(&["theme", "night"]);
    assert_eq!(c, 0, "mzdctl theme night failed: {err}");
    let shm = StateShmReader::open(&endpoint_path(&run_dir, STATE_SHM_FILE)).unwrap();
    assert!(shm.read().has_flag(MzdFlags::NIGHT_MODE));
    assert_eq!(shm.read().volume, 35);

    let (c, _, err) = run_ctl(&["theme", "day"]);
    assert_eq!(c, 0, "mzdctl theme day failed: {err}");
    assert!(
        !shm.read().has_flag(MzdFlags::NIGHT_MODE),
        "NightModePolicy::Day (1) must NOT set NIGHT_MODE!"
    );

    // 4. eq audiopilot (AudioEqParam::Audiopilot = 6) MUST succeed outside Reverse
    let (c, _, err) = run_ctl(&["eq", "audiopilot", "1"]);
    assert_eq!(c, 0, "mzdctl eq audiopilot 1 failed: {err}");

    // 5. inject reverse on -> eq MUST fail closed with InhibitedByReverse
    let (c, _, err) = run_ctl(&["inject", "reverse", "on"]);
    assert_eq!(c, 0, "mzdctl inject reverse on failed: {err}");
    assert!(shm.read().has_flag(MzdFlags::REVERSE_ACTIVE));
    let (c, _, err) = run_ctl(&["eq", "bass", "2"]);
    assert_ne!(c, 0, "eq bass during Reverse must be inhibited");
    assert!(
        err.to_lowercase().contains("reverse"),
        "expected reverse inhibition detail, got: {err}"
    );

    let _ = fs::remove_dir_all(&run_dir);
}

fn assert_canonical_injected_inputs(inp: &mut InputClient) {
    let ev1 = recv_input_timeout(inp, 2000);
    assert_eq!((ev1.kind, ev1.code, ev1.x), (InputKind::Rotary as u8, 0, 3));

    let ev2 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev2.kind, ev2.code, ev2.phase),
        (
            InputKind::Button as u8,
            CarKey::Home as u8,
            InputPhase::Down as u8
        )
    );
    let ev3 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev3.kind, ev3.code, ev3.phase),
        (
            InputKind::Button as u8,
            CarKey::Home as u8,
            InputPhase::Up as u8
        )
    );
    let ev4 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev4.kind, ev4.code, ev4.phase),
        (
            InputKind::Button as u8,
            CarKey::Back as u8,
            InputPhase::Down as u8
        )
    );

    let ev5 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev5.kind, ev5.phase, ev5.x, ev5.y),
        (InputKind::Touch as u8, InputPhase::Down as u8, 400, 240)
    );
    let ev6 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev6.kind, ev6.phase),
        (InputKind::Touch as u8, InputPhase::Up as u8)
    );
    let ev7 = recv_input_timeout(inp, 2000);
    assert_eq!(
        (ev7.kind, ev7.phase),
        (InputKind::Touch as u8, InputPhase::Cancel as u8)
    );
}

#[test]
fn inject_script_updates_shm_and_forwards_canonical_input_wire_codes() {
    let run_dir = temp_dir("inject-script");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");

    let shm = StateShmReader::open(&endpoint_path(&run_dir, STATE_SHM_FILE)).expect("open shm");
    let mut inp =
        InputClient::connect(&endpoint_path(&run_dir, INPUT_SOCK_FILE)).expect("connect input");

    let script = "\
        # Full virtual drive scenario\n\
        bose off\n\
        battery 13450\n\
        vehicle 45.5 -12.5 drive brake_off\n\
        night on 30\n\
        camera locked ntsc\n\
        reverse on vip\n\
        dial commander 3\n\
        button home tap\n\
        button back down\n\
        touch down 400 240 0\n\
        touch up 400 240 0\n\
        touch cancel 400 240 0\n\
        acc off off\n";

    let actions = parse_script(script).expect("parse script");
    assert_eq!(
        run_actions(&run_dir, &actions, 2000).expect("run actions"),
        13
    );
    assert_canonical_injected_inputs(&mut inp);

    let snap = shm.read();
    assert_eq!(
        (
            snap.max_volume,
            snap.battery_mv,
            snap.speed_kph_x10,
            snap.steering_deg_x10,
            snap.backlight_pct,
            snap.camera_sig_state
        ),
        (
            mzd_protocol::AMP_MAX_VOLUME_STANDARD,
            13_450,
            455,
            -125,
            50,
            2
        )
    );
    let expected_on = MzdFlags::NIGHT_MODE
        | MzdFlags::CAMERA_LOCKED
        | MzdFlags::REVERSE_ACTIVE
        | MzdFlags::REVERSE_VIP;
    let expected_off = MzdFlags::BOSE_AMP | MzdFlags::ACC_ON | MzdFlags::QUIESCING;
    assert_eq!(snap.flags & expected_on, expected_on);
    assert_eq!(snap.flags & expected_off, 0);

    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn docker_args_enforce_cortex_a9_cgroups_and_guest_contract() {
    let mut spec = DockerRunSpec::new(
        "debian:trixie-slim".to_string(),
        PathBuf::from("/tmp/mzd-run"),
        PathBuf::from("/tmp/mzd-data"),
        "hello-cmu".to_string(),
    );
    spec.platform = Some("linux/arm/v7".to_string());
    spec.guest_cmd = vec!["/work/hello-cmu".to_string()];

    let args = build_docker_args(&spec).expect("build docker args");
    assert!(args.contains(&"--memory=1024m".to_string()));
    assert!(args.contains(&"--memory-swap=1024m".to_string()));
    assert!(args.contains(&"--cpus=2".to_string()));
    assert!(args.contains(&"--pids-limit=256".to_string()));
    assert!(args.contains(&"--security-opt=no-new-privileges".to_string()));
    assert!(!args.contains(&"--cap-drop=SYS_TIME".to_string()));
    assert!(!args.contains(&"--cap-add=SYS_TIME".to_string()));
    assert!(args.contains(&"MZD_RUN_DIR=/run/mzd".to_string()));
    assert!(args.contains(&"MZD_GUEST_ID=hello-cmu".to_string()));
    assert!(args.contains(&"MZD_GUEST_DIR=/var/lib/mzd/guest/hello-cmu".to_string()));
    assert!(args.contains(&"MZD_DRM_DEVICE=virtual:800x480@60".to_string()));
    assert!(args.contains(&"MZD_SIM_DISPLAY_SHM=/run/mzd/display.shm".to_string()));
    assert!(args.contains(&"linux/arm/v7".to_string()));
}

#[test]
fn run_vm_executes_guest_with_contract_env_and_exits_cleanly() {
    let base = temp_dir("guest-exec");
    let run_dir = base.join("run");
    let data_dir = base.join("data");

    let cfg = VmConfig {
        run_dir: run_dir.clone(),
        data_dir: data_dir.clone(),
        guest_id: "hello-cmu".to_string(),
        script: Some("battery 12900\nbose on\n".to_string()),
        mode: VmMode::default(),
        screenshot_on_end: None,
        guest_cmd: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "test -f \"$MZD_RUN_DIR/state.shm\" && test -f \"$MZD_SIM_DISPLAY_SHM\" && test -S \"$MZD_RUN_DIR/hal.sock\" && test -S \"$MZD_RUN_DIR/input.sock\" && test -d \"$MZD_GUEST_DIR\" && test \"$MZD_GUEST_ID\" = \"hello-cmu\" && test \"$MZD_DRM_DEVICE\" = \"virtual:800x480@60\" && printf ok > \"$MZD_GUEST_DIR/wrote.txt\"".to_string(),
        ],
        docker: None,
        dry_run: false,
        amp_profile: VmAmpProfile::Bose,
    };

    let rc = run_vm(&cfg).expect("run_vm");
    assert_eq!(rc, 0);
    assert_eq!(
        fs::read_to_string(data_dir.join("wrote.txt")).expect("read wrote.txt"),
        "ok"
    );
    let _ = fs::remove_dir_all(&base);
}

/// Parse standard 8-bit RGB stored-DEFLATE PNG emitted by `mzd-vm` and return `(w, h, unique_colors)`.
fn inspect_png_header_and_colors(bytes: &[u8]) -> (u32, u32, usize, [u8; 3]) {
    assert!(bytes.len() > 64, "PNG too small: {}", bytes.len());
    assert_eq!(
        &bytes[0..8],
        &[137, 80, 78, 71, 13, 10, 26, 10],
        "missing PNG signature"
    );
    assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
    let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    assert_eq!(bytes[24], 8, "bit depth must be 8");
    assert_eq!(bytes[25], 2, "color type must be RGB (2)");

    // Decompress stored-DEFLATE IDAT payload to count unique pixel colors and inspect top-left RGB.
    let mut off = 8usize;
    let mut idat = Vec::new();
    while off + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        let kind = &bytes[off + 4..off + 8];
        let data = &bytes[off + 8..off + 8 + len];
        if kind == b"IDAT" {
            idat.extend_from_slice(data);
        }
        off += 12 + len;
    }
    assert!(idat.len() > 6, "empty IDAT");
    let mut zoff = 2usize;
    let mut raw = Vec::new();
    loop {
        let bfinal = (idat[zoff] & 1) != 0;
        let blen = u16::from_le_bytes([idat[zoff + 1], idat[zoff + 2]]) as usize;
        zoff += 5;
        raw.extend_from_slice(&idat[zoff..zoff + blen]);
        zoff += blen;
        if bfinal {
            break;
        }
    }
    let row_stride = 1 + (w as usize) * 3;
    assert_eq!(raw.len(), row_stride * (h as usize));
    let mut unique = std::collections::HashSet::new();
    let top_left = [raw[1], raw[2], raw[3]];
    for row in raw.chunks_exact(row_stride) {
        for &[r, g, b] in row[1..].as_chunks::<3>().0 {
            unique.insert((r, g, b));
            if unique.len() >= 16 {
                break;
            }
        }
        if unique.len() >= 16 {
            break;
        }
    }
    (w, h, unique.len(), top_left)
}

#[test]
fn headless_screenshot_captures_guest_display_shm_and_reverse_failover_test_card() {
    let run_dir = temp_dir("screenshot");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");
    let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
    let _host = DisplayShmHost::create(&disp_path).expect("create display.shm");

    // 1. Before Guest presents Frame 0 -> Waiting screen PNG via CLI `mzd-vm screenshot`.
    let wait_png = run_dir.join("wait.png");
    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let out = Command::new(mzd_vm_bin)
        .args([
            "screenshot",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--out",
            wait_png.to_str().unwrap(),
        ])
        .output()
        .expect("invoke mzd-vm screenshot");
    assert!(
        out.status.success(),
        "mzd-vm screenshot failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (w, h, colors, _) = inspect_png_header_and_colors(&fs::read(&wait_png).unwrap());
    assert_eq!((w, h), (DISPLAY_SHM_WIDTH, DISPLAY_SHM_HEIGHT));
    assert!(colors >= 3, "waiting screen must render multi-color UI");

    // 2. Guest presents a distinct XRGB8888 frame -> screenshot reads Guest pixels.
    let mut guest = DisplayShmGuest::open(&disp_path).expect("open display.shm");
    let mut frame = vec![0x0012_3456u32; DISPLAY_SHM_PIXEL_COUNT];
    frame[0] = 0x00AA_BBCC;
    frame[100] = 0x0011_EE22;
    guest.present_xrgb8888(&frame).expect("present");

    let guest_png = run_dir.join("guest.png");
    let src = capture_screenshot(&run_dir, None, &guest_png).expect("capture guest");
    assert_eq!(src, FrameSource::Guest(2));
    let (w, h, colors, top_left) = inspect_png_header_and_colors(&fs::read(&guest_png).unwrap());
    assert_eq!((w, h), (800, 480));
    assert_eq!(top_left, [0xAA, 0xBB, 0xCC]);
    assert!(colors >= 3);

    // 3. Inject Reverse -> L1 DRM_FAILOVER overrides Guest with simulated Reverse camera test card!
    let actions = parse_script("reverse on\n").unwrap();
    run_actions(&run_dir, &actions, 2000).unwrap();
    let rev_png = run_dir.join("reverse.png");
    let src = capture_screenshot(&run_dir, None, &rev_png).expect("capture reverse");
    assert_eq!(src, FrameSource::ReverseFailover);
    let (w, h, colors, rev_top_left) = inspect_png_header_and_colors(&fs::read(&rev_png).unwrap());
    assert_eq!((w, h), (800, 480));
    assert_ne!(
        rev_top_left,
        [0xAA, 0xBB, 0xCC],
        "DRM_FAILOVER test card must override Guest framebuffer"
    );
    assert!(
        colors >= 8,
        "Reverse test card must render color bars + guide lines"
    );

    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn mzd_vm_cli_runs_c11_hello_cmu_with_script_and_screenshot_on_end() {
    let base = temp_dir("hello-cmu-c11-vm");
    let run_dir = base.join("run");
    let data_dir = base.join("data");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("../../templates/hello-cmu/c/hello_cmu.c");
    let c_bin = base.join("hello_cmu_c");

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
            include_dir.to_str().unwrap(),
            c_src.to_str().unwrap(),
            "-o",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("compile C11 hello_cmu.c");
    assert!(
        compile.status.success(),
        "C11 compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let day_png = base.join("c11_day.png");
    let rev_png = base.join("c11_rev.png");
    let end_png = base.join("c11_end.png");
    let script_path = base.join("scenario.txt");
    let script = format!(
        "sleep 150\n\
         tuner fm 97500 KEXP\n\
         dial volume 4\n\
         touch down 400 240 0\n\
         sleep 150\n\
         screenshot {}\n\
         reverse on\n\
         sleep 120\n\
         screenshot {}\n\
         reverse off\n\
         night on 30\n\
         sleep 150\n\
         acc off\n",
        day_png.display(),
        rev_png.display()
    );
    fs::write(&script_path, script).unwrap();

    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let run = Command::new(mzd_vm_bin)
        .args([
            "run",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--guest-id",
            "hello-cmu-c",
            "--script",
            script_path.to_str().unwrap(),
            "--screenshot-on-end",
            end_png.to_str().unwrap(),
            "--",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-vm with C11 hello-cmu");
    assert!(
        run.status.success(),
        "mzd-vm run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    let day_bytes = fs::read(&day_png).expect("read day PNG");
    let rev_bytes = fs::read(&rev_png).expect("read reverse PNG");
    let end_bytes = fs::read(&end_png).expect("read end PNG");
    let (dw, dh, d_cols, _) = inspect_png_header_and_colors(&day_bytes);
    let (rw, rh, r_cols, _) = inspect_png_header_and_colors(&rev_bytes);
    let (ew, eh, e_cols, _) = inspect_png_header_and_colors(&end_bytes);
    assert_eq!((dw, dh), (800, 480));
    assert_eq!((rw, rh), (800, 480));
    assert_eq!((ew, eh), (800, 480));
    assert!(d_cols >= 5, "C11 day dashboard must be visually rich");
    assert!(
        r_cols >= 8,
        "Reverse failover test card must be visually rich"
    );
    assert!(
        e_cols >= 5,
        "C11 night end-of-run dashboard must be visually rich"
    );
    assert_ne!(
        day_bytes, rev_bytes,
        "Reverse failover frame must differ from Day dashboard"
    );
    assert_ne!(
        day_bytes, end_bytes,
        "Night end-of-run frame must differ from Day dashboard"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn gui_launch_plan_never_spawns_native_guest_under_docker_and_sets_reapable_name() {
    let long_guest_id = "a".repeat(64);
    let mut dspec = DockerRunSpec::new(
        "debian:trixie-slim".to_string(),
        PathBuf::from("/tmp/mzd-run"),
        PathBuf::from("/tmp/mzd-data"),
        long_guest_id.clone(),
    );
    dspec.guest_cmd = vec!["/work/hello-cmu".to_string()];

    // Regression [P1-1] & [P1-2]: `cmd_run` populates BOTH `docker` and `guest_cmd`;
    // `--gui --docker` MUST route strictly to DockerContainer with a bounded `--name` so
    // host native spawn never runs and GUI exit can deterministically stop/reap the container.
    let cfg_docker = VmConfig {
        run_dir: PathBuf::from("/tmp/mzd-run"),
        data_dir: PathBuf::from("/tmp/mzd-data"),
        guest_id: long_guest_id,
        script: None,
        mode: VmMode::Gui,
        screenshot_on_end: None,
        guest_cmd: vec!["/work/hello-cmu".to_string()],
        docker: Some(dspec),
        dry_run: false,
        amp_profile: VmAmpProfile::Bose,
    };
    match plan_gui_launch(&cfg_docker).expect("plan_gui_launch docker") {
        GuiLaunchPlan::DockerContainer {
            container_name,
            docker_args,
        } => {
            assert!(
                container_name.len() <= 64,
                "container_name must stay <= 64 chars: {container_name}"
            );
            assert!(validate_container_name(&container_name).is_ok());
            let name_idx = docker_args
                .iter()
                .position(|a| a == "--name")
                .expect("--name must be passed for reapable GUI Docker container");
            assert_eq!(docker_args.get(name_idx + 1), Some(&container_name));
            assert!(docker_args.contains(&"MZD_SIM_DISPLAY_SHM=/run/mzd/display.shm".to_string()));
            assert_eq!(
                docker_args.last().map(String::as_str),
                Some("/work/hello-cmu")
            );
        }
        other => panic!("expected DockerContainer plan, got {other:?}"),
    }

    // Native GUI mode (`docker == None && !guest_cmd.is_empty()`).
    let mut cfg_native = cfg_docker.clone();
    cfg_native.docker = None;
    assert_eq!(
        plan_gui_launch(&cfg_native).expect("plan_gui_launch native"),
        GuiLaunchPlan::NativeGuest(vec!["/work/hello-cmu".to_string()])
    );

    // Standalone GUI mode (`docker == None && guest_cmd.is_empty()`).
    let mut cfg_standalone = cfg_native;
    cfg_standalone.guest_cmd.clear();
    assert_eq!(
        plan_gui_launch(&cfg_standalone).expect("plan_gui_launch standalone"),
        GuiLaunchPlan::Standalone
    );

    // Fail-closed invalid container name checks.
    assert!(validate_container_name("").is_err());
    assert!(validate_container_name("-bad").is_err());
    assert!(validate_container_name("bad name").is_err());
}

#[test]
fn script_wait_ready_and_exit_after_script_captures_live_screenshot_before_teardown() {
    let base = temp_dir("exit-after-script");
    let run_dir = base.join("run");
    let data_dir = base.join("data");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("../../templates/hello-cmu/c/hello_cmu.c");
    let c_bin = base.join("hello_cmu_c");

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
            include_dir.to_str().unwrap(),
            c_src.to_str().unwrap(),
            "-o",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("compile C11 hello_cmu.c");
    assert!(compile.status.success());

    // Script uses wait-ready (zero blind startup sleep!) and omits `acc off`;
    // `--exit-after-script` MUST capture live Guest pixels into `--screenshot-on-end`
    // BEFORE stopping the Guest and exit 0 cleanly!
    let end_png = base.join("live_end.png");
    let script_path = base.join("scenario.txt");
    fs::write(
        &script_path,
        "wait-ready 5000\ntuner fm 97500 KEXP\ndial volume 4\nsleep 120\n",
    )
    .unwrap();

    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let run = Command::new(mzd_vm_bin)
        .args([
            "run",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--guest-id",
            "hello-cmu-c",
            "--script",
            script_path.to_str().unwrap(),
            "--exit-after-script",
            "--screenshot-on-end",
            end_png.to_str().unwrap(),
            "--",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-vm --exit-after-script");
    assert!(
        run.status.success(),
        "mzd-vm --exit-after-script failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    let (w, h, cols, _) = inspect_png_header_and_colors(&fs::read(&end_png).expect("read PNG"));
    assert_eq!((w, h), (800, 480));
    assert!(
        cols >= 5,
        "--screenshot-on-end with --exit-after-script must capture live multi-color Guest frame"
    );

    // Also verify `wait-ready` times out cleanly with actionable error when no Guest becomes ready.
    let timeout_dir = temp_dir("wait-ready-timeout");
    let _sim = SimServerHandle::start(&timeout_dir).unwrap();
    let actions = parse_script("wait-ready 60\n").unwrap();
    let err = run_actions(&timeout_dir, &actions, 500).unwrap_err();
    assert!(
        err.contains("timed out waiting for Guest CmdGuestReady"),
        "unexpected wait-ready error: {err}"
    );

    // Also verify `--exit-after-script` aborts a long `wait-ready` promptly when Guest crashes early.
    let crash_base = temp_dir("crash");
    let t0 = Instant::now();
    let crash_cfg = VmConfig {
        run_dir: crash_base.join("run"),
        data_dir: crash_base.join("data"),
        guest_id: "crash-guest".to_string(),
        script: Some("wait-ready 10000\n".to_string()),
        mode: VmMode::Headless {
            interactive: false,
            exit_after_script: true,
        },
        screenshot_on_end: None,
        guest_cmd: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 42".to_string(),
        ],
        docker: None,
        dry_run: false,
        amp_profile: VmAmpProfile::Bose,
    };
    let rc = run_vm(&crash_cfg).expect("run_vm early crash");
    assert_eq!(rc, 42);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "early Guest crash must abort wait-ready promptly (took {:?})",
        t0.elapsed()
    );

    let _ = fs::remove_dir_all(&crash_base);
    let _ = fs::remove_dir_all(&timeout_dir);
    let _ = fs::remove_dir_all(&base);
}

fn read_le_u32(raw: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(raw[off..off + 4].try_into().expect("4 bytes"))
}

fn assert_cam_shm_initial_abi(cam_path: &std::path::Path) {
    let meta = fs::metadata(cam_path).expect("camera.shm must exist on boot");
    assert_eq!(meta.len() as usize, CAM_SHM_TOTAL_BYTES);
    assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    let raw0 = fs::read(cam_path).expect("read initial camera.shm");
    assert_eq!(read_le_u32(&raw0, 0), CAM_SHM_MAGIC);
    assert_eq!(read_le_u32(&raw0, 4), 0, "inactive while parked");
    assert_eq!(read_le_u32(&raw0, 8), 0, "seq=0 while parked");
    assert_eq!(read_le_u32(&raw0, 12), CAM_SHM_SIM_W);
    assert_eq!(read_le_u32(&raw0, 16), CAM_SHM_SIM_H);
    assert_eq!(read_le_u32(&raw0, 24), CAM_SHM_PROVIDER_MZD_CAM);
    assert_eq!(read_le_u32(&raw0, 44), CAM_PIXFMT_RGB565_PINGPONG);
    assert_eq!(read_le_u32(&raw0, 48) as usize, CAM_SHM_SLOT_STRIDE_BYTES);
}

fn assert_cam_shm_ping_pong_active(cam_path: &std::path::Path) {
    let mut saw_slot0 = false;
    let mut saw_slot1 = false;
    let mut first_seq = 0u32;
    let mut last_seq = 0u32;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !(saw_slot0 && saw_slot1 && last_seq >= first_seq + 2) {
        let raw = fs::read(cam_path).expect("read camera.shm");
        assert_eq!(read_le_u32(&raw, 0), CAM_SHM_MAGIC);
        assert_eq!(read_le_u32(&raw, 4), 1, "active must be 1 in Reverse");
        assert_eq!(read_le_u32(&raw, 36), CAM_SHM_SIGNAL_LOCKED);
        let seq = read_le_u32(&raw, 8);
        let slot = read_le_u32(&raw, 40) as usize;
        assert!(slot <= 1);
        if first_seq == 0 {
            first_seq = seq;
        }
        last_seq = seq;
        if slot == 0 {
            saw_slot0 = true;
        } else {
            saw_slot1 = true;
        }
        let base = CAM_SHM_SLOT0_OFFSET + slot * CAM_SHM_SLOT_STRIDE_BYTES;
        let row10 = base + 10 * (CAM_SHM_SIM_W as usize) * 2;
        let left_px = u16::from_le_bytes([raw[row10], raw[row10 + 1]]);
        let right_off = row10 + ((CAM_SHM_SIM_W as usize) - 1) * 2;
        let right_px = u16::from_le_bytes([raw[right_off], raw[right_off + 1]]);
        assert_eq!(left_px, xrgb8888_to_rgb565(0xC0C0C0));
        assert_eq!(right_px, xrgb8888_to_rgb565(0x2B48B8));
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_slot0 && saw_slot1 && last_seq > first_seq,
        "camera.shm must alternate ping-pong slots and bump frame_seq (slot0={saw_slot0}, slot1={saw_slot1}, seq={first_seq}..{last_seq})"
    );
}

fn assert_cam_shm_post_reverse_coast(
    dir: &std::path::Path,
    cam_path: &std::path::Path,
    clock_offset_ms: &AtomicU64,
) -> u32 {
    let rev_off = parse_script("reverse off sim\n").expect("parse reverse off");
    run_actions(dir, &rev_off, 2000).expect("reverse off");
    let raw_coast = fs::read(cam_path).expect("read camera.shm during post-Reverse coast");
    assert_eq!(read_le_u32(&raw_coast, 4), 1, "active during warm coast");
    assert_eq!(read_le_u32(&raw_coast, 28), 0, "demand clears immediately");
    assert_eq!(read_le_u32(&raw_coast, 36), CAM_SHM_SIGNAL_LOCKED);
    let coast_seq_0 = read_le_u32(&raw_coast, 8);

    clock_offset_ms.fetch_add(250, Ordering::Relaxed);
    let mid_deadline = Instant::now() + Duration::from_millis(500);
    let mut coast_seq_mid = coast_seq_0;
    while Instant::now() < mid_deadline {
        let raw = fs::read(cam_path).expect("read camera.shm mid-coast");
        assert_eq!(read_le_u32(&raw, 4), 1, "must stay active at +250 ms");
        let seq = read_le_u32(&raw, 8);
        if seq > coast_seq_0 {
            coast_seq_mid = seq;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        coast_seq_mid > coast_seq_0,
        "must keep publishing mid-coast"
    );

    clock_offset_ms.fetch_add(CAM_SHM_POST_REVERSE_COAST_MS, Ordering::Relaxed);
    let coast_idle_deadline = Instant::now() + Duration::from_millis(500);
    let mut idle_seq = coast_seq_mid;
    let mut coast_idled = false;
    while Instant::now() < coast_idle_deadline {
        let raw = fs::read(cam_path).expect("read camera.shm after coast expiry");
        if read_le_u32(&raw, 4) == 0 && read_le_u32(&raw, 36) == CAM_SHM_SIGNAL_UNKNOWN {
            assert_eq!(read_le_u32(&raw, 28), 0);
            idle_seq = read_le_u32(&raw, 8);
            coast_idled = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(coast_idled, "must idle after 500 ms post-Reverse coast");
    idle_seq
}

fn assert_cam_shm_external_demand(cam_path: &std::path::Path, idle_seq: u32) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(cam_path)
        .expect("open camera.shm rw");
    f.seek(SeekFrom::Start(28)).expect("seek demand");
    f.write_all(&1u32.to_le_bytes()).expect("write demand=1");
    f.flush().expect("flush demand=1");

    let demand_deadline = Instant::now() + Duration::from_millis(500);
    let mut demand_seq = idle_seq;
    while Instant::now() < demand_deadline {
        let raw = fs::read(cam_path).expect("read camera.shm under external demand");
        if read_le_u32(&raw, 4) == 1 && read_le_u32(&raw, 8) > idle_seq {
            demand_seq = read_le_u32(&raw, 8);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(demand_seq > idle_seq, "demand=1 must trigger publishing");

    f.seek(SeekFrom::Start(28)).expect("seek demand");
    f.write_all(&0u32.to_le_bytes()).expect("write demand=0");
    f.flush().expect("flush demand=0");
    let idle_deadline = Instant::now() + Duration::from_millis(500);
    let mut returned_idle = false;
    while Instant::now() < idle_deadline {
        let raw = fs::read(cam_path).expect("read camera.shm after clearing demand");
        if read_le_u32(&raw, 4) == 0 {
            returned_idle = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(returned_idle, "clearing demand=0 must idle camera.shm");
}

#[test]
fn camera_shm_publishes_live_rgb565_ping_pong_and_handles_no_signal_and_demand() {
    let dir = temp_dir("cam-shm");
    let clock_offset_ms = Arc::new(AtomicU64::new(0));
    let _sim = SimServerHandle::start_with_clock(&dir, Arc::clone(&clock_offset_ms))
        .expect("start built-in sim server");
    let cam_path = endpoint_path(&dir, CAM_SHM_FILE);
    let shm_reader =
        StateShmReader::open(&endpoint_path(&dir, STATE_SHM_FILE)).expect("open state.shm");

    assert_cam_shm_initial_abi(&cam_path);

    let mut guest = HalClient::connect(&endpoint_path(&dir, HAL_SOCK_FILE)).expect("connect hal");
    guest.set_nonblocking(true).expect("nonblocking");
    guest
        .send_cmd(
            1,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
        )
        .expect("send GuestReady");
    thread::sleep(Duration::from_millis(25));
    while let Ok(Some(_)) = guest.try_recv() {}

    let rev_on = parse_script("reverse on sim\n").expect("parse reverse on");
    run_actions(&dir, &rev_on, 2000).expect("reverse on");
    let snap_rev = shm_reader.read();
    assert!(snap_rev.is_reverse() && !snap_rev.is_drm_failover());
    assert_cam_shm_ping_pong_active(&cam_path);

    let no_sig = parse_script("camera no-signal\n").expect("parse no-signal");
    run_actions(&dir, &no_sig, 2000).expect("camera no-signal");
    let raw_ns1 = fs::read(&cam_path).expect("read camera.shm on NoSignal");
    assert_eq!(
        (read_le_u32(&raw_ns1, 4), read_le_u32(&raw_ns1, 36)),
        (0, CAM_SHM_SIGNAL_WARMING)
    );
    let frozen_seq = read_le_u32(&raw_ns1, 8);
    thread::sleep(Duration::from_millis(80));
    let raw_ns2 = fs::read(&cam_path).expect("read camera.shm after NoSignal dwell");
    assert_eq!(
        (read_le_u32(&raw_ns2, 8), read_le_u32(&raw_ns2, 4)),
        (frozen_seq, 0)
    );

    let mut saw_no_sig_ev = false;
    while let Ok(Some(frame)) = guest.try_recv() {
        if let HalFrame::Event(HalEvent::Camera { signal, .. }) = frame
            && signal == CameraSignalState::NoSignal
        {
            saw_no_sig_ev = true;
        }
    }
    assert!(saw_no_sig_ev, "Guest must receive EvtCamera(NoSignal)");

    let locked = parse_script("camera locked\n").expect("parse locked");
    run_actions(&dir, &locked, 2000).expect("camera locked");
    let raw_rec = fs::read(&cam_path).expect("read camera.shm after Locked");
    assert_eq!(
        (read_le_u32(&raw_rec, 4), read_le_u32(&raw_rec, 36)),
        (1, CAM_SHM_SIGNAL_LOCKED)
    );
    assert!(read_le_u32(&raw_rec, 8) > frozen_seq);

    let idle_seq = assert_cam_shm_post_reverse_coast(&dir, &cam_path, &clock_offset_ms);
    assert_cam_shm_external_demand(&cam_path, idle_seq);

    drop(guest);
    let _ = fs::remove_dir_all(&dir);
}

fn run_exit_after_script_case(
    tag: &str,
    script: &str,
    screenshot_on_end: Option<&std::path::Path>,
    shell_cmd: &str,
) -> (PathBuf, std::process::Output) {
    let dir = temp_dir(tag);
    let script_path = dir.join("script.txt");
    fs::write(&script_path, script).expect("write script");
    let mut args = vec![
        "run".to_string(),
        "--run-dir".to_string(),
        dir.to_str().unwrap().to_string(),
        "--script".to_string(),
        script_path.to_str().unwrap().to_string(),
        "--exit-after-script".to_string(),
    ];
    if let Some(shot) = screenshot_on_end {
        args.push("--screenshot-on-end".to_string());
        args.push(shot.to_str().unwrap().to_string());
    }
    args.extend([
        "--".to_string(),
        "/bin/sh".to_string(),
        "-c".to_string(),
        shell_cmd.to_string(),
    ]);
    let out = Command::new(env!("CARGO_BIN_EXE_mzd-vm"))
        .args(&args)
        .output()
        .expect("run mzd-vm --exit-after-script");
    (dir, out)
}

#[test]
fn headless_exit_after_script_emits_structured_mzd_vm_ok_stdout_line() {
    use mzd_vm::inject::format_vm_ok_line;

    assert_eq!(
        format_vm_ok_line(Some(42), 5, 2),
        "MZD_VM_OK: ready_ms=42 script_steps=5 screenshots=2"
    );
    assert_eq!(
        format_vm_ok_line(None, 3, 0),
        "MZD_VM_OK: ready_ms=none script_steps=3 screenshots=0"
    );

    // 1. Live Guest + wait-ready + mid/end screenshots -> exact numeric ready_ms & counts.
    let dir1 = temp_dir("vm-ok-ready");
    let shot_mid = dir1.join("mid.png");
    let shot_end = dir1.join("end.png");
    let (case1_dir, out1) = run_exit_after_script_case(
        "vm-ok-ready-run",
        &format!(
            "wait-ready 5000\nnight on 40\nscreenshot {}\n",
            shot_mid.display()
        ),
        Some(&shot_end),
        "touch \"$MZD_RUN_DIR/healthy\" && sleep 5",
    );
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let ok_lines1: Vec<&str> = stdout1
        .lines()
        .filter(|l| l.starts_with("MZD_VM_OK: "))
        .collect();
    assert_eq!(ok_lines1.len(), 1, "stdout:\n{stdout1}");
    let toks1: Vec<&str> = ok_lines1[0].split_whitespace().collect();
    assert_eq!(toks1.len(), 4);
    let parsed_ms: u64 = toks1[1].strip_prefix("ready_ms=").unwrap().parse().unwrap();
    assert!(parsed_ms < 5000);
    assert_eq!((toks1[2], toks1[3]), ("script_steps=3", "screenshots=2"));
    assert!(shot_mid.is_file() && shot_end.is_file());
    let _ = fs::remove_dir_all(&case1_dir);
    let _ = fs::remove_dir_all(&dir1);

    // 2. Without wait-ready & without screenshots -> exact `ready_ms=none script_steps=2 screenshots=0`.
    let (dir2, out2) =
        run_exit_after_script_case("vm-ok-no-ready", "night on 60\nsleep 10\n", None, "sleep 5");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out2.stdout)
            .lines()
            .any(|l| l == "MZD_VM_OK: ready_ms=none script_steps=2 screenshots=0")
    );
    let _ = fs::remove_dir_all(&dir2);

    // 3-7. Crash / premature exit-0 failure cases MUST fail closed and NEVER emit MZD_VM_OK.
    for (tag, script, cmd, expected_code) in [
        ("vm-fail-guest", "wait-ready 5000\n", "exit 42", Some(42)),
        (
            "vm-premature-wait-ready",
            "wait-ready 5000\n",
            "exit 0",
            None,
        ),
        (
            "vm-crash-race",
            "wait-ready 5000\nnight on 40\n",
            "touch \"$MZD_RUN_DIR/healthy\" && exit 42",
            Some(42),
        ),
        (
            "vm-fast-crash",
            "sleep 30\nnight on 40\n",
            "exit 42",
            Some(42),
        ),
    ] {
        let (d, out) = run_exit_after_script_case(tag, script, None, cmd);
        if let Some(code) = expected_code {
            assert_eq!(out.status.code(), Some(code), "{tag}");
        } else {
            assert!(!out.status.success(), "{tag} must fail closed");
        }
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("MZD_VM_OK:"),
            "{tag} must never emit MZD_VM_OK"
        );
        let _ = fs::remove_dir_all(&d);
    }

    // Premature exit 0 mid-script must also not create unexecuted screenshot.
    let dir4 = temp_dir("vm-premature-shot");
    let shot_never = dir4.join("never-taken.png");
    let (case4_dir, out4) = run_exit_after_script_case(
        "vm-premature-exit0",
        &format!(
            "sleep 500\nnight on 40\nscreenshot {}\n",
            shot_never.display()
        ),
        None,
        "exit 0",
    );
    assert!(!out4.status.success());
    assert!(!String::from_utf8_lossy(&out4.stdout).contains("MZD_VM_OK:"));
    assert!(!shot_never.exists());
    let _ = fs::remove_dir_all(&case4_dir);
    let _ = fs::remove_dir_all(&dir4);
}
