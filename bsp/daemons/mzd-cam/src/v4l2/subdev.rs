// SPDX-License-Identifier: GPL-3.0-or-later
//! V4L2 subdev helpers, read-only ADV7182 I2C lock monitor, VDIC/ADV/FIM controls, and weave fallback.

use crate::cli::CliConfig;
use crate::pipeline::{
    V4L2_CID_DEINTERLACING_MODE, V4L2_FIELD_NONE, V4L2_FIELD_SEQ_BT, VDIC_MOTION_HIGH,
};
use crate::resync::CAM_MAX_FIM_RESYNCS_PER_REVERSE;
use crate::v4l2_sys::{
    I2C_M_RD, I2C_RDWR, I2C_SLAVE_FORCE, I2cMsg, I2cRdwrIoctlData, V4L2_CID_ADV_FAST_SWITCH,
    V4L2_CID_IMX_FIM_ENABLE, V4L2_CID_IMX_FIM_NUM, V4L2_CID_IMX_FIM_SKIP, V4L2_CID_IMX_FIM_TOL_MAX,
    V4L2_CID_IMX_FIM_TOL_MIN, V4L2_EVENT_IMX_FIM_ERR, V4L2_SUBDEV_FORMAT_ACTIVE, V4l2Control,
    V4l2EventSubscription, V4l2SubdevFormat, VIDIOC_S_CTRL, VIDIOC_SUBDEV_G_FMT,
    VIDIOC_SUBDEV_S_FMT, VIDIOC_SUBSCRIBE_EVENT, xioctl_ptr,
};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

const V4L2_SYSFS_CLASS_DIR: &str = "/sys/class/video4linux";
const ADV7182_I2C_DEV: &str = "/dev/i2c-1";
const ADV7182_I2C_ADDR: u16 = 0x20;

pub fn mono_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

pub fn log_line(msg: std::fmt::Arguments<'_>) {
    let ms = mono_ms();
    eprintln!("[{}.{:03}] {msg}", ms / 1_000, ms % 1_000);
}

macro_rules! cam_log {
    ($($arg:tt)*) => {
        $crate::v4l2::subdev::log_line(format_args!($($arg)*))
    };
}
pub(crate) use cam_log;

pub fn open_dev_cloexec(path: &str, rw: bool, nonblock: bool) -> io::Result<OwnedFd> {
    let mut flags = libc::O_CLOEXEC;
    if nonblock {
        flags |= libc::O_NONBLOCK;
    }
    Ok(OpenOptions::new()
        .read(true)
        .write(rw)
        .custom_flags(flags)
        .open(path)?
        .into())
}

/// Strictly read-only ADV7182 I2C lock handle (`/dev/i2c-1`, addr `0x20`; zero I2C writes).
pub struct Adv7182I2c {
    fd: OwnedFd,
}

impl Adv7182I2c {
    pub fn open() -> Option<Self> {
        let fd = open_dev_cloexec(ADV7182_I2C_DEV, true, false).ok()?;
        let rc = unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                I2C_SLAVE_FORCE as libc::Ioctl,
                libc::c_ulong::from(ADV7182_I2C_ADDR),
            )
        };
        (rc >= 0).then_some(Self { fd })
    }

    fn read_reg(&self, reg: u8, stop: &AtomicBool) -> Option<u8> {
        let (mut reg_byte, mut val) = (reg, 0u8);
        let mut msgs = [
            I2cMsg {
                addr: ADV7182_I2C_ADDR,
                flags: 0,
                len: 1,
                buf: &mut reg_byte,
            },
            I2cMsg {
                addr: ADV7182_I2C_ADDR,
                flags: I2C_M_RD,
                len: 1,
                buf: &mut val,
            },
        ];
        let mut rdwr = I2cRdwrIoctlData {
            msgs: msgs.as_mut_ptr(),
            nmsgs: 2,
        };
        loop {
            let rc =
                unsafe { libc::ioctl(self.fd.as_raw_fd(), I2C_RDWR as libc::Ioctl, &mut rdwr) };
            if rc == 2 {
                return Some(val);
            }
            if rc < 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                && !stop.load(Ordering::Relaxed)
            {
                continue;
            }
            return None;
        }
    }

    /// Read ADV7182 lock: `STATUS1(0x10)` bit 0 (`IN_LOCK`) == 1 and `STATUS3(0x13)` bit 4 == 0.
    pub fn poll_hw_lock(&self, stop: &AtomicBool) -> Option<(bool, u8, u8)> {
        let s1 = self.read_reg(0x10, stop)?;
        let s3 = self.read_reg(0x13, stop)?;
        Some(((s1 & 0x01) != 0 && (s3 & 0x10) == 0, s1, s3))
    }
}

pub fn open_v4l_subdev_by_names(names: &[&str], rw: bool) -> Option<(OwnedFd, String)> {
    for entry in fs::read_dir(V4L2_SYSFS_CLASS_DIR).ok()?.flatten() {
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        let Some(suffix) = fname_str.strip_prefix("v4l-subdev") else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(raw) =
            fs::read_to_string(Path::new(V4L2_SYSFS_CLASS_DIR).join(fname_str).join("name"))
        else {
            continue;
        };
        if !names.contains(&raw.trim()) {
            continue;
        }
        let dev_path = format!("/dev/{fname_str}");
        if let Ok(fd) = open_dev_cloexec(&dev_path, rw, false) {
            return Some((fd, dev_path));
        }
    }
    None
}

/// Read-only `VIDIOC_SUBDEV_G_FMT` query of `ipu2_ic_prpvf` sink pad 0 (never modifies pad 0).
pub fn query_prpvf_sink_field(stop: &AtomicBool) -> Option<u32> {
    let (fd, _) = open_v4l_subdev_by_names(&["ipu2_ic_prpvf"], false)?;
    let mut sdf = V4l2SubdevFormat {
        which: V4L2_SUBDEV_FORMAT_ACTIVE,
        pad: 0,
        ..Default::default()
    };
    unsafe { xioctl_ptr(fd.as_raw_fd(), VIDIOC_SUBDEV_G_FMT, &mut sdf, stop) }.ok()?;
    Some(sdf.format.field)
}

pub fn set_prpvf_src_pad(
    code: u32,
    width: u32,
    height: u32,
    field: u32,
    stop: &AtomicBool,
) -> bool {
    let Some((fd, dev_path)) = open_v4l_subdev_by_names(&["ipu2_ic_prpvf"], true) else {
        return false;
    };
    let mut sdf = V4l2SubdevFormat {
        which: V4L2_SUBDEV_FORMAT_ACTIVE,
        pad: 1,
        ..Default::default()
    };
    sdf.format.width = width;
    sdf.format.height = height;
    sdf.format.code = code;
    sdf.format.field = field;
    match unsafe { xioctl_ptr(fd.as_raw_fd(), VIDIOC_SUBDEV_S_FMT, &mut sdf, stop) } {
        Ok(()) => {
            cam_log!(
                "V4L2_CAM_IC_PAD: {dev_path}:1 code=0x{:04x} {}x{} field={}",
                sdf.format.code,
                sdf.format.width,
                sdf.format.height,
                sdf.format.field
            );
            sdf.format.code == code
                && sdf.format.width == width
                && sdf.format.height == height
                && (field != V4L2_FIELD_NONE || sdf.format.field == V4L2_FIELD_NONE)
        }
        Err(e) => {
            cam_log!(
                "V4L2_CAM_WARN: VIDIOC_SUBDEV_S_FMT({dev_path}:1 0x{code:04x} {width}x{height}) failed: {e}"
            );
            false
        }
    }
}

fn try_set_ctrl(fd: RawFd, id: u32, value: i32, stop: &AtomicBool) -> io::Result<()> {
    let mut ctrl = V4l2Control { id, value };
    unsafe { xioctl_ptr(fd, VIDIOC_S_CTRL, &mut ctrl, stop) }
}

pub fn configure_vdic_high_motion(stop: &AtomicBool) -> bool {
    let Some((fd, dev_path)) = open_v4l_subdev_by_names(&["ipu2_vdic"], true) else {
        cam_log!("V4L2_CAM_WARN: ipu2_vdic subdev not found for VDIC 60p HIGH_MOTION config");
        return false;
    };
    match try_set_ctrl(
        fd.as_raw_fd(),
        V4L2_CID_DEINTERLACING_MODE,
        VDIC_MOTION_HIGH,
        stop,
    ) {
        Ok(()) => {
            cam_log!(
                "V4L2_CAM_VDIC: {dev_path} deinterlacing_mode=HIGH_MOTION({VDIC_MOTION_HIGH})"
            );
            true
        }
        Err(e) => {
            cam_log!("V4L2_CAM_WARN: VIDIOC_S_CTRL DEINTERLACING_MODE on {dev_path} failed: {e}");
            false
        }
    }
}

pub fn configure_adv_fast_switch(video_fd: RawFd, stop: &AtomicBool) {
    match try_set_ctrl(video_fd, V4L2_CID_ADV_FAST_SWITCH, 1, stop) {
        Ok(()) => cam_log!("V4L2_CAM_CTRL: ADV_FAST_SWITCH=1 via=video"),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) => {
            if let Some((sd, p)) =
                open_v4l_subdev_by_names(&["adv7182 1-0020", "adv7180 1-0020"], true)
            {
                match try_set_ctrl(sd.as_raw_fd(), V4L2_CID_ADV_FAST_SWITCH, 1, stop) {
                    Ok(()) => cam_log!("V4L2_CAM_CTRL: ADV_FAST_SWITCH=1 via=subdev({p})"),
                    Err(se) => cam_log!(
                        "V4L2_CAM_WARN: VIDIOC_S_CTRL ADV_FAST_SWITCH (0x{V4L2_CID_ADV_FAST_SWITCH:08x}=1) unavailable ({se})"
                    ),
                }
            }
        }
        Err(e) => cam_log!(
            "V4L2_CAM_WARN: VIDIOC_S_CTRL ADV_FAST_SWITCH (0x{V4L2_CID_ADV_FAST_SWITCH:08x}=1) unavailable ({e})"
        ),
    }
}

fn subscribe_fim_event(video_fd: RawFd, stop: &AtomicBool) -> io::Result<()> {
    let mut sub = V4l2EventSubscription {
        type_: V4L2_EVENT_IMX_FIM_ERR,
        ..Default::default()
    };
    unsafe { xioctl_ptr(video_fd, VIDIOC_SUBSCRIBE_EVENT, &mut sub, stop) }
}

pub fn configure_fim(video_fd: RawFd, stop: &AtomicBool) -> bool {
    let mut csi_owner: Option<OwnedFd> = None;
    let ctrl_fd = match try_set_ctrl(video_fd, V4L2_CID_IMX_FIM_NUM, 16, stop) {
        Ok(()) => Some((video_fd, "video".to_string())),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) => {
            open_v4l_subdev_by_names(&["ipu2_csi1"], true).and_then(|(sd, p)| {
                let raw = sd.as_raw_fd();
                try_set_ctrl(raw, V4L2_CID_IMX_FIM_NUM, 16, stop)
                    .ok()
                    .map(|()| {
                        csi_owner = Some(sd);
                        (raw, p)
                    })
            })
        }
        Err(_) => None,
    };
    if let Some((cfd, via)) = ctrl_fd {
        for (cid, val, name) in [
            (V4L2_CID_IMX_FIM_TOL_MIN, 55, "IMX_FIM_TOL_MIN"),
            (V4L2_CID_IMX_FIM_TOL_MAX, 2500, "IMX_FIM_TOL_MAX"),
            (V4L2_CID_IMX_FIM_SKIP, 8, "IMX_FIM_SKIP"),
        ] {
            if let Err(e) = try_set_ctrl(cfd, cid, val, stop) {
                cam_log!("V4L2_CAM_WARN: VIDIOC_S_CTRL {name} (0x{cid:08x}={val}) failed ({e})");
            }
        }
        let ok = match try_set_ctrl(cfd, V4L2_CID_IMX_FIM_ENABLE, 1, stop) {
            Ok(()) => true,
            Err(e) => {
                cam_log!(
                    "V4L2_CAM_WARN: VIDIOC_S_CTRL IMX_FIM_ENABLE (0x{V4L2_CID_IMX_FIM_ENABLE:08x}=1) failed ({e})"
                );
                false
            }
        };
        drop(csi_owner);
        if ok {
            return match subscribe_fim_event(video_fd, stop) {
                Ok(()) => {
                    cam_log!(
                        "V4L2_CAM_FIM: enabled via={via} cid=0x{V4L2_CID_IMX_FIM_ENABLE:08x} ev=0x{V4L2_EVENT_IMX_FIM_ERR:08x} num=16 tol=55..2500 skip=8 cap={CAM_MAX_FIM_RESYNCS_PER_REVERSE}"
                    );
                    true
                }
                Err(e) => {
                    cam_log!("V4L2_CAM_WARN: VIDIOC_SUBSCRIBE_EVENT FIM failed ({e})");
                    false
                }
            };
        }
        return false;
    }
    let ev_ok = subscribe_fim_event(video_fd, stop).is_ok();
    cam_log!(
        "V4L2_CAM_FIM: standby via=csi_ic ev_sub={} (IDMAC FIM controls inactive on CSI->IC path)",
        if ev_ok { "ok" } else { "absent" }
    );
    ev_ok
}

/// Re-wire media graph to `weave_30i` via `/init camera-pipeline --mode weave` (zero shell),
/// verify `ipu2_ic_prpvf:0 == V4L2_FIELD_SEQ_BT`, and re-exec `/proc/self/exe` at most once.
/// Re-wire media graph to `weave_30i` via `/init camera-pipeline --mode weave` (zero shell),
/// verify `ipu2_ic_prpvf:0 == V4L2_FIELD_SEQ_BT`, and re-exec `/proc/self/exe` at most once when
/// `restart_argv` is `Some`.
pub fn trigger_vdic_weave_fallback(
    reason: &str,
    cfg: &CliConfig,
    restart_argv: Option<&[String]>,
    stop: &AtomicBool,
) {
    cam_log!("V4L2_CAM_VDIC_FALLBACK: reason={reason} -> switching media graph to weave_30i");
    if cfg.flags.no_auto_fallback() {
        cam_log!("V4L2_CAM_WARN: automatic fallback explicitly disabled");
        return;
    }
    match Command::new("/init")
        .args(["camera-pipeline", "--mode", "weave"])
        .status()
    {
        Ok(s) if s.success() => {}
        Ok(s) => {
            return cam_log!(
                "V4L2_CAM_ERR: /init camera-pipeline --mode weave failed (status={s})"
            );
        }
        Err(e) => {
            return cam_log!("V4L2_CAM_ERR: exec /init camera-pipeline --mode weave failed: {e}");
        }
    }
    if query_prpvf_sink_field(stop) != Some(V4L2_FIELD_SEQ_BT) {
        cam_log!("V4L2_CAM_ERR: weave fallback not confirmed, leaving restart to supervisor");
        return;
    }
    let Some(orig_argv) = restart_argv else {
        return;
    };
    if stop.load(Ordering::Relaxed) || cfg.flags.fallback_restarted() {
        cam_log!("V4L2_CAM_FALLBACK: skipped self-reexec (already re-execed once or stopping)");
        return;
    }
    let mut cmd = Command::new("/proc/self/exe");
    if let Some(arg0) = orig_argv.first() {
        cmd.arg0(arg0).args(&orig_argv[1..]);
    }
    let err = cmd.env("MZD_CAM_FALLBACK_RESTART", "1").exec();
    cam_log!("V4L2_CAM_ERR: weave restart failed ({err})");
}

/// Apply `MZD_CAM_NO_VDIC=1` in-place before opening `/dev/video6` (no self-reexec) and re-query
/// the live `ipu2_ic_prpvf:0` sink field so SHM capture mode reflects the switched weave graph.
pub fn apply_env_no_vdic_override(
    sink_field: Option<u32>,
    cfg: &CliConfig,
    stop: &AtomicBool,
) -> Option<u32> {
    if cfg.flags.no_vdic() && sink_field == Some(V4L2_FIELD_NONE) {
        trigger_vdic_weave_fallback("env_no_vdic", cfg, None, stop);
        return query_prpvf_sink_field(stop);
    }
    sink_field
}
