// SPDX-License-Identifier: GPL-3.0-or-later
//! Procedural `720×480` RGB565 scenes for the opt-in `mzd-vm` parking camera preview.
//! Zero binary assets or external image-decoding dependencies; rendered once at startup.
#![forbid(unsafe_code)]

use crate::cam_shm::{CAM_SHM_SIM_H, CAM_SHM_SIM_W, encode_xrgb_to_rgb565_le};

const W: usize = CAM_SHM_SIM_W as usize;
const H: usize = CAM_SHM_SIM_H as usize;

// 720-sample NTSC capture expanded onto the 800-pixel display:
// 472 samples for the perspective lens, 4 for the seam, 244 for overhead.
const SPLIT_LENS_W: usize = 472;
const SEAM_W: usize = 4;
const SPLIT_TOP_W: usize = W - SPLIT_LENS_W - SEAM_W;
const SIDE_W: usize = 254;
const SIDE_TOP_W: usize = W - 2 * (SIDE_W + SEAM_W);
const SEAM_COLOR: u32 = 0x0B0E14;

#[derive(Clone, Copy)]
struct Pane {
    x: usize,
    w: usize,
}

#[derive(Clone, Copy)]
enum Facing {
    Rear,
    Front,
}

#[derive(Clone, Copy)]
enum LensFov {
    Standard,
    Split,
    Wide,
}

#[derive(Clone, Copy)]
enum MirrorSide {
    Left,
    Right,
}

/// Pre-render all 8 `Layout` frames (`TopRear`, `RearWide`, `TopFront`, `FrontWide`, `Sides`,
/// `RearOnly`, `TopRearRhd`, `TopFrontRhd`) into `720×480` little-endian RGB565 buffers.
pub(super) fn render_all_frames() -> [Vec<u8>; 8] {
    [
        render_split(Facing::Rear, false),
        render_full(Facing::Rear, LensFov::Wide),
        render_split(Facing::Front, false),
        render_full(Facing::Front, LensFov::Wide),
        render_sides(),
        render_full(Facing::Rear, LensFov::Standard),
        render_split(Facing::Rear, true),
        render_split(Facing::Front, true),
    ]
}

fn render_full(facing: Facing, fov: LensFov) -> Vec<u8> {
    let mut fb = vec![SEAM_COLOR; W * H];
    draw_perspective(&mut fb, Pane { x: 0, w: W }, facing, fov);
    encode_xrgb_to_rgb565_le(&fb)
}

fn render_split(facing: Facing, rhd: bool) -> Vec<u8> {
    let mut fb = vec![SEAM_COLOR; W * H];
    // Swap panes only on RHD; never mirror the actual camera image.
    let (lens_x, top_x) = if rhd {
        (W - SPLIT_LENS_W, 0)
    } else {
        (0, SPLIT_LENS_W + SEAM_W)
    };
    draw_perspective(
        &mut fb,
        Pane {
            x: lens_x,
            w: SPLIT_LENS_W,
        },
        facing,
        LensFov::Split,
    );
    draw_overhead(
        &mut fb,
        Pane {
            x: top_x,
            w: SPLIT_TOP_W,
        },
        Some(facing),
    );
    encode_xrgb_to_rgb565_le(&fb)
}

fn render_sides() -> Vec<u8> {
    let mut fb = vec![SEAM_COLOR; W * H];
    draw_mirror_side(&mut fb, Pane { x: 0, w: SIDE_W }, MirrorSide::Left);
    draw_overhead(
        &mut fb,
        Pane {
            x: SIDE_W + SEAM_W,
            w: SIDE_TOP_W,
        },
        None,
    );
    draw_mirror_side(
        &mut fb,
        Pane {
            x: W - SIDE_W,
            w: SIDE_W,
        },
        MirrorSide::Right,
    );
    encode_xrgb_to_rgb565_le(&fb)
}

#[inline]
fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xFF) as f32;
        let cb = ((b >> shift) & 0xFF) as f32;
        (ca + (cb - ca) * t).round().clamp(0.0, 255.0) as u32
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

#[inline]
fn blend(dst: u32, src: u32, alpha: f32) -> u32 {
    lerp_rgb(dst, src, alpha)
}

#[inline]
fn grain(x: usize, y: usize, amp: i32) -> i32 {
    let h = ((x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263))
        .wrapping_mul(1_274_126_177);
    let v = ((h >> 24) & 0xFF) as i32 - 128;
    (v * amp) / 128
}

#[inline]
fn add_luma(col: u32, delta: i32) -> u32 {
    let ch = |shift: u32| -> u32 {
        let base = ((col >> shift) & 0xFF) as i32;
        (base + delta).clamp(0, 255) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

fn draw_perspective(fb: &mut [u32], pane: Pane, facing: Facing, fov: LensFov) {
    let (horizon_base, curve_amp, bay_spread, bumper_h) = match fov {
        LensFov::Wide => (154.0f32, 34.0f32, 0.42f32, 34.0f32),
        LensFov::Split => (166.0f32, 16.0f32, 0.34f32, 30.0f32),
        LensFov::Standard => (174.0f32, 10.0f32, 0.31f32, 36.0f32),
    };
    let (sky_top, sky_bot, wall_top, wall_bot, road_far, road_near) = match facing {
        Facing::Rear => (0x4A5B6E, 0x7A8D9E, 0x555D66, 0x3D444C, 0x2F353D, 0x454C56),
        Facing::Front => (0x5E7E9C, 0xA8C1D6, 0x7C8388, 0x596066, 0x383F48, 0x505862),
    };

    for y in 0..H {
        let row = &mut fb[y * W..y * W + W];
        for lx in 0..pane.w {
            let u = (lx as f32 + 0.5) / (pane.w as f32) * 2.0 - 1.0;
            let curve = curve_amp * u * u;
            let horizon = horizon_base + curve;
            let wall_start = horizon - 46.0;
            let fy = y as f32 + 0.5;

            let mut col = if fy < wall_start {
                let t = (fy / wall_start.max(1.0)).clamp(0.0, 1.0);
                lerp_rgb(sky_top, sky_bot, t)
            } else if fy < horizon {
                let t = ((fy - wall_start) / (horizon - wall_start).max(1.0)).clamp(0.0, 1.0);
                let base = lerp_rgb(wall_top, wall_bot, t);
                // Subtle architectural pillar rhythm along the far edge.
                let pillar = ((u * 5.0).fract().abs() < 0.08) as i32 * -14;
                add_luma(base, pillar + grain(lx, y, 3))
            } else {
                let depth = ((fy - horizon) / ((H as f32) - horizon).max(1.0)).clamp(0.0, 1.0);
                let base = lerp_rgb(road_far, road_near, depth.powf(0.75));
                let mut px = add_luma(base, grain(lx, y, 5));
                px = apply_road_markings(px, u, depth, facing, fov, bay_spread);
                px
            };

            // Bottom vehicle bumper / valance lip to ground the camera lens physically.
            let bumper_y = (H as f32) - bumper_h + 14.0 * u * u;
            if fy >= bumper_y - 2.0 {
                let cov = ((fy - (bumper_y - 2.0)) * 0.5).clamp(0.0, 1.0);
                let bumper = match facing {
                    Facing::Rear => 0x191D23,
                    Facing::Front => 0x1E232A,
                };
                col = blend(col, bumper, cov);
            }

            // Soft wide-angle lens vignette at extreme corners.
            let vig = (u * u * 0.16 + ((fy / H as f32) - 0.5).powi(2) * 0.18).min(0.28);
            row[pane.x + lx] = blend(col, 0x0A0D12, vig);
        }
    }
}

fn apply_road_markings(
    mut px: u32,
    u: f32,
    depth: f32,
    facing: Facing,
    fov: LensFov,
    bay_spread: f32,
) -> u32 {
    // Ground-plane coordinates: z grows away from the bumper (small near bottom, large at horizon).
    let z = 1.0 / (depth + 0.16);
    let world_x = u * z * bay_spread;

    match facing {
        Facing::Rear => {
            // Two painted white parking-bay stall lines flanking the vehicle.
            let stall_half = 0.88f32;
            let dist_line = (world_x.abs() - stall_half).abs() / (z * 0.045);
            if dist_line < 1.3 && depth > 0.05 && depth < 0.88 {
                let cov = (1.3 - dist_line).clamp(0.0, 1.0) * 0.82;
                px = blend(px, 0xDCE3EB, cov);
            }
            // Concrete wheel-stop curb block across the stall around mid-far depth.
            if (0.20..=0.28).contains(&depth) && world_x.abs() < 0.68 {
                let top = ((depth - 0.20) / 0.08).clamp(0.0, 1.0);
                let curb = lerp_rgb(0xA6AEB8, 0x626A74, top);
                px = blend(px, curb, 0.92);
            }
            // Wide view reveals adjacent outer bay lines.
            if matches!(fov, LensFov::Wide) {
                let outer = (world_x.abs() - 2.35).abs() / (z * 0.045);
                if outer < 1.2 && depth > 0.06 && depth < 0.82 {
                    let cov = (1.2 - outer).clamp(0.0, 1.0) * 0.65;
                    px = blend(px, 0xC4CDD7, cov);
                }
            }
        }
        Facing::Front => {
            // Cross-street / driveway apron line and amber-accented curb edge.
            if depth < 0.09 {
                let t = (depth / 0.09).clamp(0.0, 1.0);
                let curb = lerp_rgb(0xB9C1CA, 0x7A828B, t);
                px = blend(px, curb, 0.88);
            }
            // Forward parking bay / lane guide stripes.
            let lane_half = if matches!(fov, LensFov::Wide) {
                0.96
            } else {
                0.86
            };
            let dist_line = (world_x.abs() - lane_half).abs() / (z * 0.042);
            if dist_line < 1.3 && depth > 0.12 && depth < 0.88 {
                let cov = (1.3 - dist_line).clamp(0.0, 1.0) * 0.84;
                px = blend(px, 0xE2E8EE, cov);
            }
            // Wide front T-junction cross-traffic dashed center stripe near upper road.
            if matches!(fov, LensFov::Wide) && (0.14..=0.20).contains(&depth) {
                let dash = ((world_x * 1.4).rem_euclid(1.0)) < 0.55;
                if dash {
                    px = blend(px, 0xD8B44A, 0.78);
                }
            }
        }
    }
    px
}

fn draw_overhead(fb: &mut [u32], pane: Pane, highlight: Option<Facing>) {
    // Anchor below the top camera header (~58 px) so Guest overhead guides, wheel
    // markers, and sonar arcs wrap the car silhouette cleanly in both split and sides views.
    let cx = pane.w as f32 * 0.5;
    let (cy, car_hw, car_hh) = if highlight.is_some() {
        (262.0f32, 43.0f32, 108.0f32)
    } else {
        (271.0f32, 49.0f32, 122.0f32)
    };
    let stall_dx = car_hw + 32.0;

    for y in 0..H {
        let row = &mut fb[y * W..y * W + W];
        let dy = y as f32 + 0.5 - cy;
        for lx in 0..pane.w {
            let dx = lx as f32 + 0.5 - cx;
            let mut col = add_luma(0x363C45, grain(lx, y, 4));

            // Painted vertical parking-stall lines flanking the overhead car.
            let line_dist = (dx.abs() - stall_dx).abs();
            if line_dist < 4.0 && dy.abs() < 196.0 {
                let cov = ((4.0 - line_dist) * 0.65).clamp(0.0, 1.0);
                col = blend(col, 0xD5DCE4, cov);
            }
            // Rear wheel-stop bar behind the car.
            if (dy - (car_hh + 40.0)).abs() < 6.0 && dx.abs() < stall_dx - 10.0 {
                col = blend(col, 0x8F97A2, 0.90);
            }

            // Subtle directional camera-cone illumination ahead or behind the vehicle.
            if let Some(facing) = highlight {
                let cone_y = match facing {
                    Facing::Front => -dy - car_hh,
                    Facing::Rear => dy - car_hh,
                };
                if cone_y > 0.0 && cone_y < 120.0 && dx.abs() < car_hw + cone_y * 0.62 {
                    let fade = (1.0 - cone_y / 120.0) * 0.14;
                    col = blend(col, 0xDCE8F8, fade);
                }
            }

            col = draw_overhead_car_pixel(col, dx, dy, car_hw, car_hh);
            row[pane.x + lx] = col;
        }
    }
}

fn rounded_box_sdf(dx: f32, dy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = dx.abs() - (hw - r);
    let qy = dy.abs() - (hh - r);
    let out = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

fn draw_overhead_car_pixel(mut col: u32, dx: f32, dy: f32, hw: f32, hh: f32) -> u32 {
    // Ground contact shadow beneath vehicle.
    let shadow_d = rounded_box_sdf(dx, dy + 3.0, hw + 7.0, hh + 7.0, 22.0);
    if shadow_d < 8.0 {
        let s = ((8.0 - shadow_d) / 14.0).clamp(0.0, 0.55);
        col = blend(col, 0x0A0D12, s);
    }

    // Side mirrors protruding near the front A-pillars.
    let mirror_d = rounded_box_sdf(dx.abs() - (hw + 5.0), dy + hh * 0.30, 7.0, 4.0, 2.5);
    if mirror_d < 1.0 {
        col = blend(col, 0x7A242D, (1.0 - mirror_d).clamp(0.0, 1.0));
    }

    // Main metallic sedan/hatchback body shell (Mazda Soul-Red inspired tone).
    let body_d = rounded_box_sdf(dx, dy, hw, hh, 18.0);
    if body_d < 1.0 {
        let cov = (1.0 - body_d).clamp(0.0, 1.0);
        let crown = (1.0 - (dx.abs() / hw).powi(2) * 0.32).clamp(0.65, 1.0);
        let body = lerp_rgb(0x631B24, 0xA82B37, crown);
        col = blend(col, body, cov);

        // Cabin greenhouse (windshield, roof, rear window).
        let glass_d = rounded_box_sdf(dx, dy + 4.0, hw * 0.72, hh * 0.50, 11.0);
        if glass_d < 1.0 {
            col = blend(col, 0x1D2530, (1.0 - glass_d).clamp(0.0, 1.0));
        }
        let roof_d = rounded_box_sdf(dx, dy + 8.0, hw * 0.62, hh * 0.25, 8.0);
        if roof_d < 1.0 {
            col = blend(col, 0x942631, (1.0 - roof_d).clamp(0.0, 1.0));
        }

        // Front headlights (top, y < 0) and rear taillights (bottom, y > 0) for orientation.
        if dy < -hh + 13.0 && dx.abs() > hw * 0.44 && dx.abs() < hw * 0.86 {
            col = blend(col, 0xE8F1FA, 0.82);
        } else if dy > hh - 11.0 && dx.abs() > hw * 0.46 && dx.abs() < hw * 0.86 {
            col = blend(col, 0xF04444, 0.88);
        }
    }
    col
}

fn draw_mirror_side(fb: &mut [u32], pane: Pane, side: MirrorSide) {
    for y in 0..H {
        let row = &mut fb[y * W..y * W + W];
        let v = (y as f32 + 0.5) / (H as f32);
        for lx in 0..pane.w {
            // `inward` is 0 at the outer road/curb edge and 1 at the car's door flank.
            let raw_u = (lx as f32 + 0.5) / (pane.w as f32);
            let inward = match side {
                MirrorSide::Left => raw_u,
                MirrorSide::Right => 1.0 - raw_u,
            };

            let mut col = add_luma(lerp_rgb(0x343B44, 0x474F59, v), grain(pane.x + lx, y, 5));

            // Outer sidewalk & concrete curb stone running slightly diagonally forward.
            let curb_x = 0.24 - v * 0.08;
            if inward < curb_x - 0.03 {
                col = add_luma(lerp_rgb(0x7C838B, 0x9198A0, v), grain(pane.x + lx, y, 4));
            } else if inward < curb_x + 0.04 {
                let t = ((inward - (curb_x - 0.03)) / 0.07).clamp(0.0, 1.0);
                col = lerp_rgb(0xB4BCC4, 0x58606A, t);
            }

            // Crisp white clearance stripe alongside the curb.
            let stripe = (inward - (curb_x + 0.14)).abs();
            if stripe < 0.022 {
                let cov = ((0.022 - stripe) / 0.022).clamp(0.0, 1.0) * 0.75;
                col = blend(col, 0xDDE4EC, cov);
            }

            // Car body flank & front tire bulge along the inner edge.
            let flank_x = 0.80 - 0.06 * ((v - 0.45) * 2.2).powi(2).min(1.0);
            if inward > flank_x - 0.03 {
                let cov = ((inward - (flank_x - 0.03)) / 0.03).clamp(0.0, 1.0);
                let flank = lerp_rgb(
                    0x521820,
                    0x8F2430,
                    ((inward - flank_x) * 4.0).clamp(0.0, 1.0),
                );
                col = blend(col, flank, cov);
            }
            // Front wheel arch tire silhouette near upper-inner section.
            let tire_d = ((inward - 0.84) / 0.11).hypot((v - 0.34) / 0.14);
            if tire_d < 1.0 {
                col = blend(col, 0x16191F, ((1.0 - tire_d) * 3.0).clamp(0.0, 1.0));
            }

            row[pane.x + lx] = col;
        }
    }
}
