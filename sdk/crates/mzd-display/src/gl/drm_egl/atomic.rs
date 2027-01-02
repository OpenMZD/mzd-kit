// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM atomic plane discovery, zero-allocation commit builder, and GEM handle helpers.

use super::ffi::{
    DRM_IOCTL_GEM_CLOSE, DRM_IOCTL_MODE_ATOMIC, DRM_IOCTL_MODE_GETPLANE,
    DRM_IOCTL_MODE_GETPLANERESOURCES, DRM_IOCTL_MODE_GETPROPERTY, DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
    DRM_IOCTL_SET_CLIENT_CAP,
};
use crate::drm_common::DRM_FORMAT_NV12;
use crate::linux_drm_uapi::drm_ioctl;
use std::io;
use std::os::unix::io::RawFd;

const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
const DRM_PLANE_TYPE_OVERLAY: u64 = 0;
const DRM_PLANE_TYPE_PRIMARY: u64 = 1;

#[repr(C)]
#[derive(Default)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct DrmPrimeHandle {
    pub(super) handle: u32,
    pub(super) flags: u32,
    pub(super) fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModePropertyEnum {
    value: u64,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeAtomic {
    flags: u32,
    count_objs: u32,
    objs_ptr: u64,
    count_props_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    reserved: u64,
    user_data: u64,
}

// Compile-time UAPI size locks matching ARMv7 & x86_64 Linux <drm/drm.h> & <drm/drm_mode.h>.
const _: () = assert!(core::mem::size_of::<DrmGemClose>() == 8);
const _: () = assert!(core::mem::size_of::<DrmSetClientCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmPrimeHandle>() == 12);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlaneRes>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeGetPlane>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeObjGetProperties>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModePropertyEnum>() == 40);
const _: () = assert!(core::mem::size_of::<DrmModeGetProperty>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModeAtomic>() == 56);

fn prop_name_str(raw: &[u8; 32]) -> &str {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    core::str::from_utf8(&raw[..end]).unwrap_or("")
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PlanePropIds {
    pub(super) plane_id: u32,
    fb_id: u32,
    crtc_id: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    crtc_x: u32,
    crtc_y: u32,
    crtc_w: u32,
    crtc_h: u32,
    /// Optional mutable `zpos` property ID and max range value (e.g. `2` on Mazda `DP-FG`).
    zpos_max: Option<(u32, u64)>,
    /// Optional mutable `COLOR_ENCODING` property ID and `BT.601` enum value (`0`).
    color_encoding_bt601: Option<(u32, u64)>,
    /// Optional mutable `COLOR_RANGE` property ID and `limited` enum value (`0`).
    color_range_limited: Option<(u32, u64)>,
}

pub(super) struct AtomicOverlayCaps {
    pub(super) primary: PlanePropIds,
    pub(super) overlay: PlanePropIds,
    pub(super) overlay_formats: Vec<u32>,
}

pub(super) struct RegisteredOverlaySlot {
    pub(super) fb_id: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// Zero-allocation stack builder for `DRM_IOCTL_MODE_ATOMIC` commits on the 60 Hz hot path.
pub(super) struct AtomicCommitBuilder {
    objs: [u32; 2],
    count_props: [u32; 2],
    props: [u32; 28],
    vals: [u64; 28],
    n_objs: usize,
    n_props: usize,
}

impl AtomicCommitBuilder {
    pub(super) const fn new() -> Self {
        Self {
            objs: [0; 2],
            count_props: [0; 2],
            props: [0; 28],
            vals: [0; 28],
            n_objs: 0,
            n_props: 0,
        }
    }

    #[inline]
    fn push_prop(&mut self, obj_idx: usize, prop_id: u32, value: u64) {
        self.props[self.n_props] = prop_id;
        self.vals[self.n_props] = value;
        self.n_props += 1;
        self.count_props[obj_idx] += 1;
    }

    pub(super) fn push_plane_enable(
        &mut self,
        p: &PlanePropIds,
        crtc_id: u32,
        fb_id: u32,
        src_size: (u32, u32),
        crtc_size: (u32, u32),
        apply_overlay_extras: bool,
    ) {
        let (src_w, src_h) = src_size;
        let (crtc_w, crtc_h) = crtc_size;
        let obj_idx = self.n_objs;
        self.objs[obj_idx] = p.plane_id;
        self.count_props[obj_idx] = 0;
        self.n_objs += 1;

        self.push_prop(obj_idx, p.fb_id, u64::from(fb_id));
        self.push_prop(obj_idx, p.crtc_id, u64::from(crtc_id));
        self.push_prop(obj_idx, p.src_x, 0);
        self.push_prop(obj_idx, p.src_y, 0);
        self.push_prop(obj_idx, p.src_w, u64::from(src_w) << 16);
        self.push_prop(obj_idx, p.src_h, u64::from(src_h) << 16);
        self.push_prop(obj_idx, p.crtc_x, 0);
        self.push_prop(obj_idx, p.crtc_y, 0);
        self.push_prop(obj_idx, p.crtc_w, u64::from(crtc_w));
        self.push_prop(obj_idx, p.crtc_h, u64::from(crtc_h));
        if apply_overlay_extras {
            if let Some((pid, zmax)) = p.zpos_max {
                self.push_prop(obj_idx, pid, zmax);
            }
            if let Some((pid, enc)) = p.color_encoding_bt601 {
                self.push_prop(obj_idx, pid, enc);
            }
            if let Some((pid, rng)) = p.color_range_limited {
                self.push_prop(obj_idx, pid, rng);
            }
        }
    }

    pub(super) fn push_plane_disable(&mut self, p: &PlanePropIds) {
        let obj_idx = self.n_objs;
        self.objs[obj_idx] = p.plane_id;
        self.count_props[obj_idx] = 0;
        self.n_objs += 1;

        self.push_prop(obj_idx, p.fb_id, 0);
        self.push_prop(obj_idx, p.crtc_id, 0);
        self.push_prop(obj_idx, p.src_x, 0);
        self.push_prop(obj_idx, p.src_y, 0);
        self.push_prop(obj_idx, p.src_w, 0);
        self.push_prop(obj_idx, p.src_h, 0);
        self.push_prop(obj_idx, p.crtc_x, 0);
        self.push_prop(obj_idx, p.crtc_y, 0);
        self.push_prop(obj_idx, p.crtc_w, 0);
        self.push_prop(obj_idx, p.crtc_h, 0);
    }

    pub(super) fn commit(&self, fd: RawFd, flags: u32, user_data: u64) -> io::Result<()> {
        let mut req = DrmModeAtomic {
            flags,
            count_objs: self.n_objs as u32,
            objs_ptr: self.objs.as_ptr() as usize as u64,
            count_props_ptr: self.count_props.as_ptr() as usize as u64,
            props_ptr: self.props.as_ptr() as usize as u64,
            prop_values_ptr: self.vals.as_ptr() as usize as u64,
            reserved: 0,
            user_data,
        };
        drm_ioctl(fd, DRM_IOCTL_MODE_ATOMIC, &mut req)
    }
}

fn query_range_max(fd: RawFd, gp: &mut DrmModeGetProperty) -> Option<u64> {
    if (gp.flags & DRM_MODE_PROP_RANGE) == 0 || gp.count_values < 2 {
        return None;
    }
    let cv = (gp.count_values as usize).min(16);
    let mut vals = vec![0u64; cv];
    gp.values_ptr = vals.as_mut_ptr() as usize as u64;
    gp.count_values = cv as u32;
    gp.count_enum_blobs = 0;
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, gp).ok()?;
    Some(vals[1])
}

fn query_enum_matching<F>(fd: RawFd, gp: &mut DrmModeGetProperty, pred: F) -> Option<u64>
where
    F: Fn(&str) -> bool,
{
    if (gp.flags & DRM_MODE_PROP_ENUM) == 0 || gp.count_enum_blobs == 0 {
        return None;
    }
    let ce = (gp.count_enum_blobs as usize).min(16);
    let mut enums = vec![DrmModePropertyEnum::default(); ce];
    gp.enum_blob_ptr = enums.as_mut_ptr() as usize as u64;
    gp.count_enum_blobs = ce as u32;
    gp.count_values = 0;
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, gp).ok()?;
    enums
        .iter()
        .find(|e| pred(prop_name_str(&e.name)))
        .map(|e| e.value)
}

fn discover_plane_props(fd: RawFd, plane_id: u32) -> Option<(u64, PlanePropIds)> {
    let mut obj = DrmModeObjGetProperties {
        obj_id: plane_id,
        obj_type: DRM_MODE_OBJECT_PLANE,
        ..DrmModeObjGetProperties::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj).ok()?;
    let count = obj.count_props as usize;
    if count == 0 || count > 128 {
        return None;
    }
    let mut prop_ids = vec![0u32; count];
    let mut prop_vals = vec![0u64; count];
    obj.props_ptr = prop_ids.as_mut_ptr() as usize as u64;
    obj.prop_values_ptr = prop_vals.as_mut_ptr() as usize as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj).ok()?;

    let mut plane_type: Option<u64> = None;
    let mut p = PlanePropIds {
        plane_id,
        fb_id: 0,
        crtc_id: 0,
        src_x: 0,
        src_y: 0,
        src_w: 0,
        src_h: 0,
        crtc_x: 0,
        crtc_y: 0,
        crtc_w: 0,
        crtc_h: 0,
        zpos_max: None,
        color_encoding_bt601: None,
        color_range_limited: None,
    };

    for (&pid, &val) in prop_ids.iter().zip(prop_vals.iter()) {
        let mut gp = DrmModeGetProperty {
            prop_id: pid,
            ..DrmModeGetProperty::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut gp).is_err() {
            continue;
        }
        let mutable = (gp.flags & DRM_MODE_PROP_IMMUTABLE) == 0;
        let name = prop_name_str(&gp.name);
        match name {
            "type" => plane_type = Some(val),
            "FB_ID" => p.fb_id = pid,
            "CRTC_ID" => p.crtc_id = pid,
            "SRC_X" => p.src_x = pid,
            "SRC_Y" => p.src_y = pid,
            "SRC_W" => p.src_w = pid,
            "SRC_H" => p.src_h = pid,
            "CRTC_X" => p.crtc_x = pid,
            "CRTC_Y" => p.crtc_y = pid,
            "CRTC_W" => p.crtc_w = pid,
            "CRTC_H" => p.crtc_h = pid,
            "zpos" if mutable => {
                if let Some(max_val) = query_range_max(fd, &mut gp) {
                    p.zpos_max = Some((pid, max_val));
                }
            }
            "COLOR_ENCODING" if mutable => {
                if let Some(v) = query_enum_matching(fd, &mut gp, |s| s.contains("601")) {
                    p.color_encoding_bt601 = Some((pid, v));
                }
            }
            "COLOR_RANGE" if mutable => {
                if let Some(v) =
                    query_enum_matching(fd, &mut gp, |s| s.to_ascii_lowercase().contains("limited"))
                {
                    p.color_range_limited = Some((pid, v));
                }
            }
            _ => {}
        }
    }

    let ptype = plane_type?;
    let required = [
        p.fb_id, p.crtc_id, p.src_x, p.src_y, p.src_w, p.src_h, p.crtc_x, p.crtc_y, p.crtc_w,
        p.crtc_h,
    ];
    if required.contains(&0) {
        return None;
    }

    Some((ptype, p))
}

pub(super) fn discover_atomic_overlay(fd: RawFd, crtc_idx: u32) -> Option<AtomicOverlayCaps> {
    if crtc_idx >= 32 {
        return None;
    }
    let crtc_bit = 1u32 << crtc_idx;

    let mut cap_univ = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
        value: 1,
    };
    drm_ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &mut cap_univ).ok()?;

    let mut cap_atomic = DrmSetClientCap {
        capability: DRM_CLIENT_CAP_ATOMIC,
        value: 1,
    };
    drm_ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &mut cap_atomic).ok()?;

    let mut pres = DrmModeGetPlaneRes::default();
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut pres).ok()?;
    let n_planes = pres.count_planes as usize;
    if n_planes == 0 || n_planes > 64 {
        return None;
    }
    let mut plane_ids = vec![0u32; n_planes];
    pres.plane_id_ptr = plane_ids.as_mut_ptr() as usize as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut pres).ok()?;

    let mut primary: Option<PlanePropIds> = None;
    let mut overlay: Option<(PlanePropIds, Vec<u32>)> = None;

    for &pid in &plane_ids {
        let mut gp = DrmModeGetPlane {
            plane_id: pid,
            ..DrmModeGetPlane::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut gp).is_err() {
            continue;
        }
        if (gp.possible_crtcs & crtc_bit) == 0 {
            continue;
        }
        let n_fmts = (gp.count_format_types as usize).min(128);
        let mut fmts = vec![0u32; n_fmts];
        if n_fmts > 0 {
            gp.format_type_ptr = fmts.as_mut_ptr() as usize as u64;
            gp.count_format_types = n_fmts as u32;
            if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut gp).is_err() {
                continue;
            }
        }

        let Some((ptype, props)) = discover_plane_props(fd, pid) else {
            continue;
        };
        if ptype == DRM_PLANE_TYPE_PRIMARY && primary.is_none() {
            primary = Some(props);
        } else if ptype == DRM_PLANE_TYPE_OVERLAY
            && fmts.contains(&DRM_FORMAT_NV12)
            && overlay.is_none()
        {
            overlay = Some((props, fmts));
        }
        if primary.is_some() && overlay.is_some() {
            break;
        }
    }

    let (overlay_props, overlay_formats) = overlay?;
    Some(AtomicOverlayCaps {
        primary: primary?,
        overlay: overlay_props,
        overlay_formats,
    })
}

pub(super) fn drm_gem_close(fd: RawFd, handle: u32) {
    if handle != 0 {
        let mut arg = DrmGemClose { handle, pad: 0 };
        let _ = drm_ioctl(fd, DRM_IOCTL_GEM_CLOSE, &mut arg);
    }
}
