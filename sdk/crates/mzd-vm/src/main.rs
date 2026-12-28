// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-vm` CLI — 1-command virtual Mazda Connect Gen-1 CMU runner & event injector.
#![forbid(unsafe_code)]

use mzd_vm::docker::DockerRunSpec;
use mzd_vm::inject::{SCRIPT_COMMANDS, parse_command, parse_script, run_actions, send_action};
use mzd_vm::render::capture_screenshot;
use mzd_vm::{VmAmpProfile, VmConfig, VmMode, read_state_summary, run_vm};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() {
    eprintln!(
        "mzd-vm — Virtual Mazda Connect Gen-1 CMU runner (PROTOCOL_V1)\n\n\
         USAGE:\n\
         \x20 mzd-vm run [OPTIONS] [-- <GUEST_CMD> [ARGS...]]\n\
         \x20 mzd-vm inject [--run-dir <DIR>] [--script <FILE> | <CMD> [ARGS...]]\n\
         \x20 mzd-vm screenshot [--run-dir <DIR>] --out <FILE.png>\n\
         \x20 mzd-vm status [--run-dir <DIR>]\n\n\
         RUN OPTIONS:\n\
         \x20 --run-dir <DIR>             Runtime IPC dir (default: $MZD_RUN_DIR or temp dir)\n\
         \x20 --data-dir <DIR>            Persistent guest dir (default: <run-dir>/guest-data)\n\
         \x20 --guest-id <ID>             Guest ID (default: demo-guest)\n\
         \x20 --bose <on|off>             Initial amplifier profile (default: on = Bose; off = Standard)\n\
         \x20 --script <FILE>             Scenario file with inject commands (wait-ready, reverse, dial, ...)\n\
         \x20 --exit-after-script         Stop Guest & exit cleanly once --script completes (captures --screenshot-on-end before teardown)\n\
         \x20 --interactive               Read live inject commands from stdin\n\
         \x20 --gui                       Open native 800x480 graphical CMU simulator (Cocoa / Wayland / Win32)\n\
         \x20 --screenshot-on-end <PNG>   Save 800x480 PNG before exit (pre-teardown with --exit-after-script; use in-script `screenshot` for mid-run frames)\n\
         \x20 --docker                    Run guest in Cortex-A9 Docker cgroup container (--memory=1024m --cpus=2)\n\
         \x20 --image <IMAGE>             Docker image (required with --docker)\n\
         \x20 --platform <PLAT>           Optional Docker platform (e.g. linux/arm/v7)\n\
         \x20 --work-dir <DIR>            Optional host dir mounted read-only at /work in Docker\n\
         \x20 --dry-run                   Print Docker invocation without executing\n\n\
         INJECT / SCRIPT COMMANDS:"
    );
    for doc in SCRIPT_COMMANDS {
        eprintln!("  {:<44} {}", doc.syntax, doc.summary);
    }
}

fn default_run_dir() -> PathBuf {
    if let Ok(v) = env::var("MZD_RUN_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    env::temp_dir().join(format!("mzd-vm-{}", std::process::id()))
}

struct RunArgs {
    run_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    guest_id: String,
    amp_profile: VmAmpProfile,
    script_path: Option<PathBuf>,
    mode: VmMode,
    screenshot_on_end: Option<PathBuf>,
    use_docker: bool,
    image: Option<String>,
    platform: Option<String>,
    work_dir: Option<PathBuf>,
    dry_run: bool,
    guest_cmd: Vec<String>,
    show_help: bool,
}

fn parse_bose_profile(raw: &str) -> Result<VmAmpProfile, String> {
    match raw {
        "on" | "1" | "true" => Ok(VmAmpProfile::Bose),
        "off" | "0" | "false" => Ok(VmAmpProfile::Standard),
        other => Err(format!("invalid --bose '{other}' (expected on|off)")),
    }
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut parsed = RunArgs {
        run_dir: None,
        data_dir: None,
        guest_id: "demo-guest".to_string(),
        amp_profile: VmAmpProfile::Bose,
        script_path: None,
        mode: VmMode::default(),
        screenshot_on_end: None,
        use_docker: false,
        image: None,
        platform: None,
        work_dir: None,
        dry_run: false,
        guest_cmd: Vec::new(),
        show_help: false,
    };
    let mut interactive = false;
    let mut exit_after_script = false;
    let mut gui = false;

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            parsed.guest_cmd = args[i + 1..].to_vec();
            break;
        }
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                parsed.run_dir = Some(PathBuf::from(args.get(i).ok_or("--run-dir requires path")?));
            }
            "--data-dir" => {
                i += 1;
                parsed.data_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--data-dir requires path")?,
                ));
            }
            "--guest-id" => {
                i += 1;
                parsed.guest_id = args.get(i).ok_or("--guest-id requires value")?.clone();
            }
            "--bose" => {
                i += 1;
                let v = args
                    .get(i)
                    .map(String::as_str)
                    .ok_or("--bose requires on|off")?;
                parsed.amp_profile = parse_bose_profile(v)?;
            }
            "--script" => {
                i += 1;
                parsed.script_path =
                    Some(PathBuf::from(args.get(i).ok_or("--script requires path")?));
            }
            "--exit-after-script" => exit_after_script = true,
            "--interactive" | "-i" => interactive = true,
            "--gui" => gui = true,
            "--screenshot-on-end" => {
                i += 1;
                parsed.screenshot_on_end = Some(PathBuf::from(
                    args.get(i).ok_or("--screenshot-on-end requires PNG path")?,
                ));
            }
            "--docker" => parsed.use_docker = true,
            "--image" => {
                i += 1;
                parsed.image = Some(args.get(i).ok_or("--image requires name")?.clone());
            }
            "--platform" => {
                i += 1;
                parsed.platform = Some(args.get(i).ok_or("--platform requires value")?.clone());
            }
            "--work-dir" => {
                i += 1;
                parsed.work_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--work-dir requires path")?,
                ));
            }
            "--dry-run" => parsed.dry_run = true,
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            other => return Err(format!("unknown run option: {other}")),
        }
        i += 1;
    }

    if exit_after_script && parsed.script_path.is_none() {
        return Err("--exit-after-script requires --script <FILE>".to_string());
    }
    if parsed.guest_cmd.is_empty() && parsed.script_path.is_none() && !parsed.use_docker && !gui {
        interactive = true;
    }
    parsed.mode = if gui {
        VmMode::Gui
    } else {
        VmMode::Headless {
            interactive,
            exit_after_script,
        }
    };
    Ok(parsed)
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    let parsed = parse_run_args(args)?;
    if parsed.show_help {
        usage();
        return Ok(0);
    }

    let run_dir = parsed.run_dir.unwrap_or_else(default_run_dir);
    let data_dir = parsed
        .data_dir
        .unwrap_or_else(|| run_dir.join("guest-data"));
    let script = match parsed.script_path {
        Some(p) => Some(
            fs::read_to_string(&p)
                .map_err(|e| format!("failed to read script {}: {e}", p.display()))?,
        ),
        None => None,
    };

    let docker = if parsed.use_docker {
        let img = parsed.image.ok_or("--docker requires --image <IMAGE>")?;
        let mut spec = DockerRunSpec::new(
            img,
            run_dir.clone(),
            data_dir.clone(),
            parsed.guest_id.clone(),
        );
        spec.platform = parsed.platform;
        spec.work_dir = parsed.work_dir;
        spec.guest_cmd = parsed.guest_cmd.clone();
        Some(spec)
    } else {
        None
    };

    let cfg = VmConfig {
        run_dir,
        data_dir,
        guest_id: parsed.guest_id,
        script,
        mode: parsed.mode,
        screenshot_on_end: parsed.screenshot_on_end,
        guest_cmd: parsed.guest_cmd,
        docker,
        dry_run: parsed.dry_run,
        amp_profile: parsed.amp_profile,
    };
    run_vm(&cfg)
}

fn cmd_inject(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut script_path: Option<PathBuf> = None;
    let mut cmd_tokens: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "--script" => {
                i += 1;
                script_path = Some(PathBuf::from(args.get(i).ok_or("--script requires path")?));
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            _ => {
                cmd_tokens = args[i..].to_vec();
                break;
            }
        }
        i += 1;
    }

    if let Some(p) = script_path {
        let text =
            fs::read_to_string(&p).map_err(|e| format!("read script {}: {e}", p.display()))?;
        let actions = parse_script(&text)?;
        let n = run_actions(&run_dir, &actions, 2000)?;
        println!(
            "ok: injected {n} script action(s) into {}",
            run_dir.display()
        );
        return Ok(0);
    }

    if cmd_tokens.is_empty() {
        return Err("missing inject command or --script <FILE>".to_string());
    }
    let refs: Vec<&str> = cmd_tokens.iter().map(String::as_str).collect();
    let action = parse_command(&refs)?;
    send_action(&run_dir, &action, 2000)?;
    if let Ok(summary) = read_state_summary(&run_dir) {
        println!("ok | {summary}");
    } else {
        println!("ok");
    }
    Ok(0)
}

fn cmd_screenshot(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut out_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "--out" | "-o" => {
                i += 1;
                out_path = Some(PathBuf::from(args.get(i).ok_or("--out requires PNG path")?));
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            other => return Err(format!("unknown screenshot option: {other}")),
        }
        i += 1;
    }
    let out = out_path.ok_or("screenshot requires --out <FILE.png>")?;
    let src = capture_screenshot(&run_dir, None, &out)?;
    println!(
        "ok: wrote 800x480 PNG to {} (source={})",
        out.display(),
        src.label()
    );
    Ok(0)
}

fn cmd_status(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            other => return Err(format!("unknown status option: {other}")),
        }
        i += 1;
    }
    let summary = read_state_summary(&run_dir)?;
    println!("{summary}");
    Ok(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(sub) = args.first().map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };
    let res = match sub {
        "run" => cmd_run(&args[1..]),
        "inject" => cmd_inject(&args[1..]),
        "screenshot" => cmd_screenshot(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "-h" | "--help" => {
            usage();
            Ok(0)
        }
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match res {
        Ok(code) => ExitCode::from((code & 0xFF) as u8),
        Err(e) => {
            eprintln!("mzd-vm error: {e}");
            ExitCode::from(1)
        }
    }
}
