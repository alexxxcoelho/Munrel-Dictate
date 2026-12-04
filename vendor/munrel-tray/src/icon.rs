// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The status item's icon: the Munrel mark ([`logo`], shared by Munrel and
//! Munrel Dictate). The microphone glyph drawn from signed distances is kept
//! for hosts that want a generic glyph.

/// How the glyph is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Black glyph on transparency. macOS tints a template image itself
    /// (light / dark menu bar, highlighted state).
    Template,
    /// White glyph on a dark rounded square: readable on a light or a dark
    /// Windows taskbar, which does not tint icons.
    Badge,
}

/// The style each platform expects.
pub fn platform_style() -> Style {
    if cfg!(target_os = "macos") {
        Style::Template
    } else {
        Style::Badge
    }
}

/// The status item's icon: the Munrel mark (the menu-bar icon), as RGBA
/// pixels (row-major) with its width and height. macOS: the black mark,
/// shown as a template image (the system tints it). Windows: the white mark
/// on a dark rounded square, readable on any taskbar. Made from the
/// menu-bar icon `tray-idle.png`.
pub fn logo(style: Style) -> (Vec<u8>, u32, u32) {
    match style {
        Style::Template => (
            include_bytes!("../assets/logo-template-52x64.rgba").to_vec(),
            52,
            64,
        ),
        Style::Badge => (
            include_bytes!("../assets/logo-badge-64x64.rgba").to_vec(),
            64,
            64,
        ),
    }
}

/// RGBA pixels (row-major, `size * size * 4` bytes) of the microphone glyph.
pub fn microphone(size: u32, style: Style) -> Vec<u8> {
    let size = size.max(8);
    let scale = size as f32 / 32.0;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Sample the pixel centre in a 32×32 design space.
            let px = (x as f32 + 0.5) / scale;
            let py = (y as f32 + 0.5) / scale;
            let glyph = coverage(glyph_distance(px, py) * scale);
            match style {
                Style::Template => pixels.extend_from_slice(&[0, 0, 0, to_byte(glyph)]),
                Style::Badge => {
                    let badge = coverage(rounded_square(px, py) * scale);
                    // White glyph over a near-black square.
                    let ink = 0x1f as f32 + (255.0 - 0x1f as f32) * glyph;
                    let ink = ink.round() as u8;
                    pixels.extend_from_slice(&[ink, ink, ink, to_byte(badge.max(glyph))]);
                }
            }
        }
    }
    pixels
}

fn to_byte(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Signed distance (negative inside) → pixel coverage, one pixel of
/// anti-aliasing.
fn coverage(distance_px: f32) -> f32 {
    (0.5 - distance_px).clamp(0.0, 1.0)
}

/// Distance to the union of the capsule, the cradle arc, the stem and the base.
fn glyph_distance(x: f32, y: f32) -> f32 {
    let capsule = segment(x, y, (16.0, 8.0), (16.0, 14.0)) - 4.5;
    // The cradle: a ring of radius 8.5 around the capsule's lower centre,
    // kept only below that centre.
    let ring = ((x - 16.0).hypot(y - 14.0) - 8.5).abs() - 1.1;
    let cradle = if y >= 14.0 { ring } else { ring.max(14.0 - y) };
    let stem = segment(x, y, (16.0, 22.5), (16.0, 26.5)) - 1.1;
    let base = segment(x, y, (11.5, 27.0), (20.5, 27.0)) - 1.1;
    capsule.min(cradle).min(stem).min(base)
}

fn rounded_square(x: f32, y: f32) -> f32 {
    let half = 15.0;
    let radius = 7.0;
    let qx = (x - 16.0).abs() - (half - radius);
    let qy = (y - 16.0).abs() - (half - radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (ax, ay) = (x - a.0, y - a.1);
    let (bx, by) = (b.0 - a.0, b.1 - a.1);
    let t = ((ax * bx + ay * by) / (bx * bx + by * by)).clamp(0.0, 1.0);
    (ax - bx * t).hypot(ay - by * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(pixels: &[u8], size: u32, x: u32, y: u32) -> u8 {
        pixels[((y * size + x) * 4 + 3) as usize]
    }

    #[test]
    fn the_buffer_has_one_rgba_pixel_per_cell() {
        for size in [16, 22, 32, 44, 64] {
            assert_eq!(
                microphone(size, Style::Template).len(),
                (size * size * 4) as usize
            );
            assert_eq!(
                microphone(size, Style::Badge).len(),
                (size * size * 4) as usize
            );
        }
    }

    #[test]
    fn the_template_is_a_black_glyph_on_transparency() {
        let size = 32;
        let pixels = microphone(size, Style::Template);
        // Capsule centre is ink, corners are empty.
        assert_eq!(alpha(&pixels, size, 16, 10), 255);
        assert_eq!(alpha(&pixels, size, 0, 0), 0);
        assert_eq!(alpha(&pixels, size, 31, 31), 0);
        // The gap between the capsule and the cradle stays transparent.
        assert_eq!(alpha(&pixels, size, 16, 19), 0);
        assert!(pixels
            .chunks(4)
            .all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0));
    }

    #[test]
    fn the_badge_is_opaque_inside_and_white_on_the_glyph() {
        let size = 32;
        let pixels = microphone(size, Style::Badge);
        let at = |x: u32, y: u32| {
            &pixels[((y * size + x) * 4) as usize..((y * size + x) * 4 + 4) as usize]
        };
        assert_eq!(at(16, 10), &[255, 255, 255, 255]);
        assert_eq!(at(4, 16)[3], 255, "the square fills the background");
        assert!(at(4, 16)[0] < 64, "the background is dark");
        assert_eq!(at(0, 0)[3], 0, "rounded corners stay transparent");
    }

    #[test]
    fn the_glyph_is_symmetric() {
        let size = 32;
        let pixels = microphone(size, Style::Template);
        for y in 0..size {
            for x in 0..size / 2 {
                assert_eq!(
                    alpha(&pixels, size, x, y),
                    alpha(&pixels, size, size - 1 - x, y),
                    "({x}, {y})"
                );
            }
        }
    }
}
