use std::f32::consts::{FRAC_PI_2, PI};

use egui::{Color32, Pos2, Rect, Sense, Shape, TextWrapMode};
use shadcn_egui::components::text::TextLook;
use shadcn_egui::style::{Paint, Prop, Recipe, Role, State, TextSize, Weight};

/// Pure Signal brand palette (Option 2A).
pub const BRAND_PRIMARY_DARK: Color32 = Color32::from_rgb(0x38, 0xBD, 0xF8);
pub const BRAND_PRIMARY_LIGHT: Color32 = Color32::from_rgb(0x02, 0x84, 0xC7);
pub const BRAND_ACCENT_DARK: Color32 = Color32::from_rgb(0x22, 0xD3, 0xEE);
pub const BRAND_ACCENT_LIGHT: Color32 = Color32::from_rgb(0x06, 0xB6, 0xD4);
pub const BRAND_SERVER_LIVE: Color32 = Color32::from_rgb(0x10, 0xB9, 0x81);

/// Returns `(primary, accent)` Pure Signal brand colors for the active theme mode.
pub fn brand_colors(is_dark: bool) -> (Color32, Color32) {
    if is_dark {
        (BRAND_PRIMARY_DARK, BRAND_ACCENT_DARK)
    } else {
        (BRAND_PRIMARY_LIGHT, BRAND_ACCENT_LIGHT)
    }
}

/// Paints the Option 2A Zero-Frame (`0+Z`) vector logomark at `size × size` logical pixels.
pub fn draw_logo_mark(ui: &mut egui::Ui, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let is_dark = ui.visuals().dark_mode;
    let (primary, accent) = brand_colors(is_dark);
    let painter = ui.painter();

    let map_pt = |x: f32, y: f32| -> Pos2 {
        let sx = ((x - 64.0) * 1.12 + 64.0) / 128.0;
        let sy = ((y - 64.0) * 1.12 + 64.0) / 128.0;
        Pos2::new(
            rect.min.x + sx * rect.width(),
            rect.min.y + sy * rect.height(),
        )
    };

    let paint_poly = |pts: &[(f32, f32)], color: Color32| {
        let mapped: Vec<Pos2> = pts.iter().map(|&(x, y)| map_pt(x, y)).collect();
        painter.add(Shape::convex_polygon(mapped, color, egui::Stroke::NONE));
    };

    let paint_arc_ring = |cx: f32, cy: f32, a0: f32, a1: f32, color: Color32| {
        const STEPS: usize = 6;
        let r_out = 16.0_f32;
        let r_in = 2.0_f32;
        for i in 0..STEPS {
            let t0 = a0 + (a1 - a0) * (i as f32 / STEPS as f32);
            let t1 = a0 + (a1 - a0) * ((i + 1) as f32 / STEPS as f32);
            let (s0, c0) = t0.sin_cos();
            let (s1, c1) = t1.sin_cos();
            paint_poly(
                &[
                    (cx + r_out * c0, cy + r_out * s0),
                    (cx + r_out * c1, cy + r_out * s1),
                    (cx + r_in * c1, cy + r_in * s1),
                    (cx + r_in * c0, cy + r_in * s0),
                ],
                color,
            );
        }
    };

    // Top-left Zero-Frame bracket
    paint_arc_ring(40.0, 42.0, PI, 1.5 * PI, primary);
    paint_poly(
        &[(40.0, 26.0), (85.0, 26.0), (71.0, 40.0), (40.0, 40.0)],
        primary,
    );
    paint_poly(
        &[(24.0, 42.0), (38.0, 42.0), (38.0, 73.0), (24.0, 86.0)],
        primary,
    );

    // Bottom-right Zero-Frame bracket
    paint_arc_ring(88.0, 86.0, 0.0, FRAC_PI_2, primary);
    paint_poly(
        &[(57.0, 88.0), (88.0, 88.0), (88.0, 102.0), (43.0, 102.0)],
        primary,
    );
    paint_poly(
        &[(90.0, 55.0), (104.0, 42.0), (104.0, 86.0), (90.0, 86.0)],
        primary,
    );

    // Central diagonal Z beam
    paint_poly(
        &[
            (91.0, 26.0),
            (97.0, 27.0),
            (101.0, 31.0),
            (102.0, 37.0),
            (37.0, 102.0),
            (31.0, 101.0),
            (27.0, 97.0),
            (26.0, 91.0),
        ],
        accent,
    );

    response
}

/// Renders the `ZeroCast` wordmark (`Zero` in foreground semibold + `Cast` in primary medium).
pub fn draw_wordmark(ui: &mut egui::Ui, size: TextSize) {
    let zero_recipe = Recipe {
        text_size: Prop::fixed(size),
        weight: Prop::fixed(Weight::Semibold),
        ..Recipe::default()
    };
    let cast_recipe = Recipe {
        text_size: Prop::fixed(size),
        weight: Prop::fixed(Weight::Medium),
        text: Prop::fixed(Paint::Role(Role::Primary, 1.0)),
        ..Recipe::default()
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        TextLook::resolve(ui, &[&zero_recipe], State::NONE)
            .heading(true)
            .label(ui, "Zero", TextWrapMode::Extend);
        TextLook::resolve(ui, &[&cast_recipe], State::NONE)
            .heading(true)
            .label(ui, "Cast", TextWrapMode::Extend);
    });
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn blend_over(dst: [f32; 3], src: [f32; 3], alpha: f32) -> [f32; 3] {
    let a = alpha.clamp(0.0, 1.0);
    [
        dst[0] * (1.0 - a) + src[0] * a,
        dst[1] * (1.0 - a) + src[1] * a,
        dst[2] * (1.0 - a) + src[2] * a,
    ]
}

#[inline]
fn smooth_cov(dist: f32, aa: f32) -> f32 {
    (0.5 - dist / aa).clamp(0.0, 1.0)
}

/// Renders an RGBA8 Option 2A Dark Tile app/tray icon using 4×4 supersampled SDF evaluation.
pub fn render_app_icon_rgba(size: u32, server_online: bool) -> Vec<u8> {
    let size = size.max(1);
    let mut out = vec![0u8; (size * size * 4) as usize];

    const BG_START: [f32; 3] = [10.0, 16.0, 29.0]; // #0A101D
    const BG_END: [f32; 3] = [18.0, 33.0, 61.0]; // #12213D
    const PRIMARY: [f32; 3] = [
        BRAND_PRIMARY_DARK.r() as f32,
        BRAND_PRIMARY_DARK.g() as f32,
        BRAND_PRIMARY_DARK.b() as f32,
    ];
    const ACCENT: [f32; 3] = [
        BRAND_ACCENT_DARK.r() as f32,
        BRAND_ACCENT_DARK.g() as f32,
        BRAND_ACCENT_DARK.b() as f32,
    ];
    const LIVE_GREEN: [f32; 3] = [
        BRAND_SERVER_LIVE.r() as f32,
        BRAND_SERVER_LIVE.g() as f32,
        BRAND_SERVER_LIVE.b() as f32,
    ];
    const WHITE: [f32; 3] = [255.0, 255.0, 255.0];

    let inv_size = 128.0 / size as f32;
    let aa = (inv_size * 0.85).max(0.45);
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;

    // Supersample 4x4 grid per pixel for crisp icons at 16px, 32px, and 64px.
    const SUB: usize = 4;
    let sub_step = 1.0 / SUB as f32;
    let sub_norm = 1.0 / (SUB * SUB) as f32;

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = (px as f32 + (sx as f32 + 0.5) * sub_step) * inv_size;
                    let y = (py as f32 + (sy as f32 + 0.5) * sub_step) * inv_size;

                    let d_tile = sd_rounded_box(x - 64.0, y - 64.0, 60.0, 60.0, 28.0);
                    let tile_a = smooth_cov(d_tile, aa);
                    if tile_a <= 0.0 && !server_online {
                        continue;
                    }

                    let mut rgb = BG_END;
                    let mut a = tile_a;

                    if tile_a > 0.0 {
                        // Diagonal gradient along (8,6) -> (120,122)
                        let t_bg = ((x - 8.0) * 112.0 + (y - 6.0) * 116.0) / (112.0 * 112.0 + 116.0 * 116.0);
                        rgb = lerp_rgb(BG_START, BG_END, t_bg);

                        // Subtle radial Sky glow at (97.28, 28.16)
                        let gd = ((x - 97.28).powi(2) + (y - 28.16).powi(2)).sqrt() / 76.8;
                        if gd < 1.0 {
                            rgb = blend_over(rgb, PRIMARY, (1.0 - gd) * 0.22);
                        }

                        // Specular sheen in top half
                        if (4.0..64.0).contains(&y) {
                            let sheen = ((64.0 - y) / 60.0) * 0.12;
                            rgb = blend_over(rgb, WHITE, sheen);
                        }

                        // Inner rim stroke centered at d_tile = -0.75 (width 1.5)
                        let d_rim = (d_tile + 0.75).abs() - 0.75;
                        let rim_cov = smooth_cov(d_rim, aa);
                        if rim_cov > 0.0 {
                            rgb = blend_over(rgb, PRIMARY, rim_cov * 0.32);
                        }

                        // Zero-Frame (0+Z) outer/inner brackets
                        let d_outer = sd_rounded_box(x - 64.0, y - 64.0, 40.0, 38.0, 16.0);
                        let d_inner = sd_rounded_box(x - 64.0, y - 64.0, 26.0, 24.0, 2.0);
                        let d_frame = d_outer.max(-d_inner);
                        let d_diag_cut = (17.0 - ((x + y) - 128.0).abs()) * inv_sqrt2;
                        let d_brackets = d_frame.max(d_diag_cut);
                        let bracket_cov = smooth_cov(d_brackets, aa);
                        if bracket_cov > 0.0 {
                            rgb = blend_over(rgb, PRIMARY, bracket_cov);
                        }

                        // Central diagonal Z beam rotated 45 deg around (64,64)
                        let dx = x - 64.0;
                        let dy = y - 64.0;
                        let u = (dx - dy) * inv_sqrt2;
                        let v = (dx + dy) * inv_sqrt2;
                        let d_beam = sd_rounded_box(u, v, 50.0, 7.78, 7.78);
                        let beam_cov = smooth_cov(d_beam, aa);
                        if beam_cov > 0.0 {
                            let t_diag = ((94.0 - x) * 60.0 + (y - 28.0) * 72.0) / (60.0 * 60.0 + 72.0 * 72.0);
                            let beam_col = lerp_rgb(ACCENT, PRIMARY, t_diag);
                            rgb = blend_over(rgb, beam_col, beam_cov);
                        }
                    }

                    if server_online {
                        let d_dot_center = ((x - 102.0).powi(2) + (y - 102.0).powi(2)).sqrt();
                        let cutout_cov = smooth_cov(d_dot_center - 22.0, aa);
                        if cutout_cov > 0.0 {
                            let dot_cov = smooth_cov(d_dot_center - 15.0, aa);
                            let dot_rgb = blend_over(BG_END, LIVE_GREEN, dot_cov);
                            if a <= 0.0 {
                                rgb = dot_rgb;
                                a = cutout_cov;
                            } else {
                                rgb = blend_over(rgb, dot_rgb, cutout_cov);
                                a = a.max(cutout_cov);
                            }
                        }
                    }

                    acc_r += rgb[0] * a;
                    acc_g += rgb[1] * a;
                    acc_b += rgb[2] * a;
                    acc_a += a;
                }
            }

            let avg_a = (acc_a * sub_norm).clamp(0.0, 1.0);
            let idx = ((py * size + px) * 4) as usize;
            if avg_a > 0.0 {
                let inv_a = sub_norm / avg_a;
                out[idx] = (acc_r * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 1] = (acc_g * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = (acc_b * inv_a).round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = (avg_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let _ = Rect::NOTHING;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_rgba_has_expected_size_and_live_dot_diff() {
        let idle = render_app_icon_rgba(32, false);
        let live = render_app_icon_rgba(32, true);
        assert_eq!(idle.len(), 32 * 32 * 4);
        assert_eq!(live.len(), 32 * 32 * 4);

        let non_empty_alpha = idle.as_chunks::<4>().0.iter().filter(|px| px[3] > 0).count();
        assert!(non_empty_alpha > 400, "icon should have substantial opaque coverage");
        assert_ne!(idle, live, "server_online live dot must alter rendered tray pixels");
    }
}
