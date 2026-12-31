// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal early board init: cold GPIO safety, GNSS straps, early DO_WDI kicker,
//! dynamic `imx-drm` lookup, IRQ affinity, ALSA codec setup, and camera pipeline.

use crate::util::{
    init_log, is_regular, read_first_line, run_capture, run_quiet, write_atomic, write_sysctl,
};
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

pub const DEFAULT_GPIO_ROOT: &str = "/sys/class/gpio";
pub const DEFAULT_CAM_MODE_FILE: &str = "/run/mzd-init/camera-pipeline-mode";

fn export_gpio(root: &Path, pin: u32) {
    if !root.join(format!("gpio{pin}")).is_dir() {
        let _ = write_sysctl(&root.join("export"), &pin.to_string());
    }
}

pub fn pulse_hw_wdi(root: &Path, pulse_us: u64) -> bool {
    let val = root.join("gpio84/value");
    if !write_sysctl(&val, "1") {
        return false;
    }
    if pulse_us > 0 {
        thread::sleep(Duration::from_micros(pulse_us));
    }
    let _ = write_sysctl(&val, "0");
    true
}

pub fn init_gnss_board_gpio(root: &Path) -> String {
    export_gpio(root, 115);
    export_gpio(root, 135);
    let (v115, v135) = (root.join("gpio115/value"), root.join("gpio135/value"));
    if !is_regular(&v115)
        || !is_regular(&v135)
        || !write_sysctl(&root.join("gpio115/direction"), "in")
        || !write_sysctl(&root.join("gpio135/direction"), "in")
    {
        let msg = "mzd-init: GNSS_GPIO_INIT skipped (straps unreadable)".to_owned();
        init_log(&msg);
        return msg;
    }
    let (s0, s1) = (read_first_line(&v115, 16), read_first_line(&v135, 16));
    let (Some(a), Some(b)) = (s0.as_deref(), s1.as_deref()) else {
        return "mzd-init: GNSS_GPIO_INIT skipped (invalid strap)".to_owned();
    };
    if !matches!(a, "0" | "1") || !matches!(b, "0" | "1") {
        return "mzd-init: GNSS_GPIO_INIT skipped (non-binary strap)".to_owned();
    }
    export_gpio(root, 83);
    export_gpio(root, 161);
    let (d83, d161) = (
        root.join("gpio83/direction"),
        root.join("gpio161/direction"),
    );
    if !is_regular(&d83) || !is_regular(&d161) {
        return "mzd-init: GNSS_GPIO_INIT skipped (control gpios missing)".to_owned();
    }
    let msg = if a == "0" && b == "0" {
        let _ = write_sysctl(&d161, "low");
        let _ = write_sysctl(&d83, "high");
        "mzd-init: GNSS_GPIO_INIT rev=legacy-teseo2 gpio83=high gpio161=low".to_owned()
    } else {
        let _ = write_sysctl(&d83, "low");
        let _ = write_sysctl(&d161, "high");
        format!(
            "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056={a} tp1029={b} gpio83=low gpio161=high"
        )
    };
    init_log(&msg);
    msg
}

pub fn init_cold_gpio_safety(root: &Path, pulse_us: u64) {
    for (pin, dir) in [(106, "in"), (16, "high"), (84, "low")] {
        export_gpio(root, pin);
        let _ = write_sysctl(&root.join(format!("gpio{pin}/direction")), dir);
    }
    let _ = pulse_hw_wdi(root, pulse_us);
    let _ = init_gnss_board_gpio(root);
}

pub fn spawn_early_wdi_kicker(gpio_root: PathBuf, health_file: PathBuf) {
    let _ = thread::Builder::new()
        .name("mzd-wdi".into())
        .spawn(move || {
            loop {
                if is_regular(&health_file) && fs::metadata(&health_file).is_ok_and(|m| m.len() > 0)
                {
                    break;
                }
                let _ = pulse_hw_wdi(&gpio_root, 500);
                thread::sleep(Duration::from_secs(1));
            }
        });
}

pub fn discover_imx_drm_node(sys_drm: &Path, dev_dri: &Path) -> Option<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(sys_drm)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries.into_iter().find_map(|card| {
        let name = card.file_name()?.to_str()?;
        if !name.starts_with("card") || name.contains('-') {
            return None;
        }
        let uevent = fs::read_to_string(card.join("device/uevent")).ok()?;
        uevent
            .lines()
            .any(|l| matches!(l.trim(), "DRIVER=imx-drm" | "OF_COMPATIBLE_0=fsl,imx-drm"))
            .then(|| dev_dri.join(name))
    })
}

pub fn tune_early_sysctls(proc_root: &Path, sys_root: &Path) {
    for (p, v) in [
        (proc_root.join("sys/net/unix/max_dgram_qlen"), "512"),
        (
            proc_root.join("sys/net/ipv4/tcp_slow_start_after_idle"),
            "0",
        ),
        (proc_root.join("sys/kernel/printk"), "2 4 1 3"),
        (
            sys_root.join("module/coda_vpu/parameters/disable_reorder"),
            "1",
        ),
    ] {
        let _ = write_sysctl(&p, v);
    }
}

/// Synchronously set `IFF_UP` on a network interface via `SIOCGIFFLAGS` / `SIOCSIFFLAGS` (zero fork).
pub fn bring_up_interface(ifname: &str) -> io::Result<()> {
    let bytes = ifname.as_bytes();
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid interface name: {ifname:?}"),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: Valid AF_INET datagram control socket for netdevice ioctls.
        let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw >= 0` is a unique newly created socket fd.
        let sock = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `libc::ifreq` is POD.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, &b) in ifr.ifr_name.iter_mut().zip(bytes.iter()) {
            *dst = b as libc::c_char;
        }
        // SAFETY: `sock` is a valid AF_INET socket and `ifr` is a valid `libc::ifreq`.
        if unsafe {
            libc::ioctl(
                sock.as_raw_fd(),
                libc::SIOCGIFFLAGS as libc::Ioctl,
                &raw mut ifr,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `SIOCGIFFLAGS` populated `ifr_ifru.ifru_flags`.
        let flags = unsafe { ifr.ifr_ifru.ifru_flags };
        if (flags & libc::IFF_UP as libc::c_short) == 0 {
            ifr.ifr_ifru.ifru_flags = flags | ((libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short);
            // SAFETY: Setting `IFF_UP | IFF_RUNNING` on `ifr` via `SIOCSIFFLAGS`.
            if unsafe {
                libc::ioctl(
                    sock.as_raw_fd(),
                    libc::SIOCSIFFLAGS as libc::Ioctl,
                    &raw mut ifr,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// Bring loopback (`lo`) up synchronously before launching Guest daemons so `127.0.0.1` binds
/// succeed even when early radio networking is deferred (e.g. Live-USB boots).
pub fn bring_up_loopback() -> io::Result<()> {
    bring_up_interface("lo")
}

fn is_usb_wifi_driver(name: &str) -> bool {
    name.starts_with("rtw88_")
        || name.starts_with("rtw89_")
        || ["mt76x0u", "mt76x2u", "mt7921u", "mt7925u"].contains(&name)
}

/// Installed boots only: a USB Wi-Fi dongle plugged in at power-on can enumerate while `/` is still
/// the Stage 1 `slot-initramfs`, so its driver finds no firmware. `/lib/firmware` is complete by now,
/// so probe such interfaces once more. Live-USB boots don't need it (the kernel's firmware loader
/// waits for the initramfs). A dongle that already has a network device is probed again too: rtw88
/// loads firmware in the background and keeps `wlan1` registered, but unusable, when that fails.
/// Touches only vendor-class interfaces that have a dongle driver, or no driver and no network
/// device. Returns the interfaces it probed.
pub fn reprobe_early_usb_wifi(usb_root: &Path, p3_booted: &Path) -> Vec<String> {
    let mut probed = Vec::new();
    if !is_regular(p3_booted) {
        return probed;
    }
    let Ok(rd) = fs::read_dir(usb_root.join("devices")) else {
        return probed;
    };
    for e in rd.flatten() {
        let (dev, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
        if !name.contains(':')
            || read_first_line(&dev.join("bInterfaceClass"), 8).as_deref() != Some("ff")
        {
            continue;
        }
        let driver = fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|t| Some(t.file_name()?.to_string_lossy().into_owned()));
        match driver.as_deref() {
            Some(d) if is_usb_wifi_driver(d) => {
                let _ = write_sysctl(&dev.join("driver/unbind"), &name);
            }
            Some(_) => continue,
            None if dev.join("net").is_dir() => continue,
            None => {}
        }
        let _ = write_sysctl(&usb_root.join("drivers_probe"), &name);
        // A wired iPhone also has driverless vendor-class interfaces: stay quiet about those.
        if driver.is_some() || dev.join("driver").exists() {
            init_log(&format!(
                "USB_WIFI_REPROBE: interface={name} previous_driver={}",
                driver.as_deref().unwrap_or("none")
            ));
        }
        probed.push(name);
    }
    probed
}

pub fn apply_irq_affinity(proc_root: &Path) {
    if let Ok(irqs) = fs::read_to_string(proc_root.join("interrupts")) {
        for line in irqs.lines() {
            let Some((irq, rest)) = line.trim_start().split_once(':') else {
                continue;
            };
            if irq.is_empty() || !irq.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let mask = if ["coda", "vdoa", "2040000", "etnaviv", "gpu", "imx_drm"]
                .iter()
                .any(|k| rest.contains(k))
            {
                Some("2")
            } else if ["mmc1", "2020000", "200c000"]
                .iter()
                .any(|k| rest.contains(k))
            {
                Some("1")
            } else {
                None
            };
            if let Some(m) = mask {
                let _ = write_sysctl(&proc_root.join(format!("irq/{irq}/smp_affinity")), m);
            }
        }
    }
    if let Ok(rd) = fs::read_dir(proc_root) {
        for e in rd.flatten() {
            let Some(pid) = e
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&p| p > 1)
            else {
                continue;
            };
            if read_first_line(&e.path().join("comm"), 64)
                .is_some_and(|c| c.starts_with("wl12xx") || c.contains("wl12xx_wq"))
            {
                // SAFETY: Valid kernel worker thread PID.
                unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, -20) };
            }
        }
    }
}

pub fn promote_pid_nice0(proc_root: &Path, pid: libc::pid_t) {
    if pid <= 1 {
        return;
    }
    let mut any = false;
    if let Ok(rd) = fs::read_dir(proc_root.join(pid.to_string()).join("task")) {
        for tid in rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()))
            .filter(|&t| t > 1)
        {
            // SAFETY: Valid TID passed to setpriority(2).
            unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 0) };
            any = true;
        }
    }
    if !any {
        // SAFETY: Valid PID passed to setpriority(2).
        unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, 0) };
    }
}

pub fn init_alsa_mixer() {
    let amixer = Path::new("/usr/bin/amixer");
    let has_ctl =
        fs::symlink_metadata("/dev/snd/controlC0").is_ok_and(|m| m.file_type().is_char_device());
    if !has_ctl || !amixer.exists() {
        return;
    }
    ensure_codec_mclk();
    for args in [
        &["-D", "hw:0", "sset", "PCM", "127"][..],
        &["-D", "hw:0", "sset", "Left DAC Mux", "DAC_L1"],
        &["-D", "hw:0", "sset", "Right DAC Mux", "DAC_R1"],
        &["-D", "hw:0", "sset", "Left Line Mixer DACL1", "on"],
        &["-D", "hw:0", "sset", "Right Line Mixer DACR1", "on"],
        &["-D", "hw:0", "sset", "Line DAC", "118", "unmute"],
        &["-D", "hw:0", "sset", "Line", "4", "unmute"],
        &["-D", "hw:0", "cset", "name='PGA Capture Volume'", "0,0"],
        &["-D", "hw:0", "cset", "name='PGA Capture Switch'", "on,on"],
        &[
            "-D",
            "hw:0",
            "cset",
            "name='Left PGA Mixer Line1L Switch'",
            "on",
        ],
        &[
            "-D",
            "hw:0",
            "cset",
            "name='Right PGA Mixer Line1R Switch'",
            "on",
        ],
    ] {
        let _ = run_quiet(amixer, args);
    }
}

fn devmem_read(addr: &str) -> Option<u32> {
    let out = run_capture(Path::new("devmem"), &[addr, "32"])?;
    u32::from_str_radix(
        out.trim().trim_start_matches("0x").trim_start_matches("0X"),
        16,
    )
    .ok()
}

fn ensure_codec_mclk() {
    let Some(orig) = devmem_read("0x020e02ec").filter(|v| (v & 7) == 4) else {
        return;
    };
    if !run_quiet(
        Path::new("devmem"),
        &["0x020e02ec", "32", &format!("0x{:08x}", orig | 0x10)],
    ) {
        return;
    }
    for attempt in 0..=2 {
        let (mut m0, mut m1) = (0u32, 0u32);
        for _ in 0..16 {
            if let Some(p) = devmem_read("0x020b0008") {
                if (p & 0x8000) != 0 {
                    m1 += 1;
                } else {
                    m0 += 1;
                }
            }
        }
        if m0 > 0 && m1 > 0 {
            break;
        }
        if attempt < 2
            && let Some(c) = devmem_read("0x020c4060")
        {
            let lo = c & 0xFFFF;
            for (bits, ms) in [
                (0x000E_0000u32, 1),
                (0x010E_0000, 2),
                (0x002E_0000, 1),
                (0x012E_0000, 1),
            ] {
                let _ = run_quiet(
                    Path::new("devmem"),
                    &["0x020c4060", "32", &format!("0x{:08x}", lo | bits)],
                );
                thread::sleep(Duration::from_millis(ms));
            }
        }
    }
    let _ = run_quiet(
        Path::new("devmem"),
        &["0x020e02ec", "32", &format!("0x{orig:08x}")],
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraPipelineMode {
    Auto,
    Vdic,
    Weave,
}

pub fn verify_vdic_topology(topo: &str) -> bool {
    let (mut cur, mut pad, mut flags) = ("", -1i32, 0u16);
    for line in topo.lines() {
        if line.starts_with("- entity ") {
            cur = ["ipu2_csi1", "ipu2_vdic", "ipu2_ic_prp", "ipu2_ic_prpvf"]
                .into_iter()
                .find(|e| line.contains(&format!(": {e} (")))
                .unwrap_or("");
            pad = -1;
            continue;
        }
        if let Some(p) = line
            .trim_start()
            .strip_prefix("pad")
            .and_then(|r| r.split_once(':'))
            .and_then(|(n, _)| n.parse().ok())
        {
            pad = p;
        }
        match (cur, pad) {
            ("ipu2_csi1", 1) => {
                if line.contains("-> \"ipu2_vdic\":0 [ENABLED]") {
                    flags |= 1 << 0;
                }
                if line.contains("-> \"ipu2_ic_prp\":0 [ENABLED]") {
                    flags |= 1 << 7;
                }
            }
            ("ipu2_csi1", 2) if line.contains("-> \"ipu2_csi1 capture\":0 [ENABLED]") => {
                flags |= 1 << 8
            }
            ("ipu2_vdic", 0) if line.contains("720x480") && line.contains("field:seq-bt") => {
                flags |= 1 << 1
            }
            ("ipu2_vdic", 2) => {
                if line.contains("720x480") && line.contains("field:none") {
                    flags |= 1 << 2;
                }
                if line.contains("-> \"ipu2_ic_prp\":0 [ENABLED]") {
                    flags |= 1 << 3;
                }
            }
            ("ipu2_ic_prp", 1) if line.contains("-> \"ipu2_ic_prpenc\":0 [ENABLED]") => {
                flags |= 1 << 9
            }
            ("ipu2_ic_prp", 2) if line.contains("-> \"ipu2_ic_prpvf\":0 [ENABLED]") => {
                flags |= 1 << 4
            }
            ("ipu2_ic_prpvf", 0) if line.contains("720x480") && line.contains("field:none") => {
                flags |= 1 << 5
            }
            ("ipu2_ic_prpvf", 1) if line.contains("-> \"ipu2_ic_prpvf capture\":0 [ENABLED]") => {
                flags |= 1 << 6
            }
            _ => {}
        }
    }
    (flags & 0x007F) == 0x007F && (flags & 0x0380) == 0
}

fn apply_mctl(mctl: &Path, sensor: &str, steps: &[&str]) -> bool {
    steps.iter().all(|&step| {
        if step == "-r" {
            return run_quiet(mctl, &["-r"]);
        }
        let Some((flag, arg)) = step.split_once(' ') else {
            return false;
        };
        let rendered = arg.replace("{s}", sensor);
        run_quiet(mctl, &[flag, &rendered])
    })
}

/// Map `mzdd --camera-boot-mode` token (`standard`, `progressive`, `auto-standard`,
/// `auto-progressive`) to `(MZD_CAM_VDIC, MZD_CAM_BOOT_PREFERENCE)`.
pub fn parse_camera_boot_mode_token(tok: &str) -> (&'static str, &'static str) {
    match tok.trim() {
        "progressive" => ("1", "progressive"),
        "auto-progressive" => ("1", "auto"),
        "auto-standard" => ("0", "auto"),
        _ => ("0", "standard"),
    }
}

pub fn configure_camera_pipeline(
    req: CameraPipelineMode,
    vdic_enabled: bool,
    mctl: &Path,
    mode_file: &Path,
) -> Result<String, String> {
    const VDIC: &[&str] = &[
        "-r",
        "-l '{s}':0->'ipu2_csi1_mux':1[1]",
        "-l 'ipu2_csi1_mux':2->'ipu2_csi1':0[1]",
        "-l 'ipu2_csi1':2->'ipu2_csi1 capture':0[0]",
        "-l 'ipu2_csi1':1->'ipu2_ic_prp':0[0]",
        "-l 'ipu2_csi1':1->'ipu2_vdic':0[1]",
        "-l 'ipu2_vdic':2->'ipu2_ic_prp':0[1]",
        "-l 'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]",
        "-l 'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]",
        "-V '{s}':0[fmt:UYVY8_2X8/720x240 field:alternate]",
        "-V 'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]",
        "-V 'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]",
        "-V 'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]",
        "-V 'ipu2_vdic':0[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]",
        "-V 'ipu2_vdic':2[fmt:AYUV8_1X32/720x480@1001/60000 field:none]",
        "-V 'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]",
        "-V 'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]",
        "-V 'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480@1001/60000 field:none]",
    ];
    const WEAVE: &[&str] = &[
        "-r",
        "-l '{s}':0->'ipu2_csi1_mux':1[1]",
        "-l 'ipu2_csi1_mux':2->'ipu2_csi1':0[1]",
        "-l 'ipu2_csi1':2->'ipu2_csi1 capture':0[0]",
        "-l 'ipu2_csi1':1->'ipu2_ic_prp':0[1]",
        "-l 'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]",
        "-l 'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]",
        "-V '{s}':0[fmt:UYVY8_2X8/720x240 field:alternate]",
        "-V 'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]",
        "-V 'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]",
        "-V 'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]",
        "-V 'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480 field:seq-bt]",
        "-V 'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]",
        "-V 'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480 field:seq-bt]",
    ];
    if !mctl.exists() {
        return Err("media-ctl missing".into());
    }
    let topo = run_capture(mctl, &["-p"]).unwrap_or_default();
    let sensor = if topo.contains("adv7182 1-0020") {
        "adv7182 1-0020"
    } else {
        "adv7180 1-0020"
    };
    if topo.contains("ipu2_vdic")
        && (req == CameraPipelineMode::Vdic || (req == CameraPipelineMode::Auto && vdic_enabled))
        && apply_mctl(mctl, sensor, VDIC)
        && verify_vdic_topology(&run_capture(mctl, &["-p"]).unwrap_or_default())
    {
        let _ = write_atomic(mode_file, b"vdic_60p\n", 0o644);
        let msg = format!("CAMERA_PIPELINE_MODE: mode=vdic_60p sensor={sensor}");
        init_log(&msg);
        return Ok(msg);
    }
    if !apply_mctl(mctl, sensor, WEAVE) {
        return Err(format!("media-ctl weave pipeline failed for {sensor}"));
    }
    let _ = write_atomic(mode_file, b"weave_30i\n", 0o644);
    let msg = format!("CAMERA_PIPELINE_MODE: mode=weave_30i sensor={sensor}");
    init_log(&msg);
    Ok(msg)
}
