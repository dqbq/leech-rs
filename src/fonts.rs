//! Bundled custom fonts (user order: "Use custom font").
//!
//! Upstream loads New York (serif) and SF-like system sans faces
//! (`look.blood`); Apple font files are never bundled. Instead the
//! port embeds OFL faces chosen to sit close to the reference
//! screenshots: Source Serif 4 Display (transitional serif, the
//! wordmark/total/hero-number voice) and Inter Regular/Medium/
//! SemiBold (the UI sans). Subset to Latin + UI punctuation with
//! fontTools; sources, versions and licences in `assets/fonts/`.
//!
//! The GPUI window registers these bytes with the text system; the
//! CPU `--shot`/`--render` paths rasterize the same bytes with
//! `ab_glyph`, so no text depends on system fonts.

use std::borrow::Cow;
use std::sync::OnceLock;

use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont, point};

pub const SERIF_FAMILY: &str = "Source Serif 4 Display";
pub const SANS_FAMILY: &str = "Inter";

const SERIF_BYTES: &[u8] = include_bytes!("../assets/fonts/SourceSerif4Display-Regular.ttf");
const SANS_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const SANS_MEDIUM_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-Medium.ttf");
const SANS_SEMIBOLD_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");

/// Every embedded face, for GPUI `text_system().add_fonts`.
pub fn embedded() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(SERIF_BYTES),
        Cow::Borrowed(SANS_BYTES),
        Cow::Borrowed(SANS_MEDIUM_BYTES),
        Cow::Borrowed(SANS_SEMIBOLD_BYTES),
    ]
}

/// One bundled face. Serif is display-only (wordmark, total, hero
/// numbers); sans weights map upstream regular/medium/semibold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Face {
    Serif,
    Sans,
    SansMedium,
    SansSemiBold,
}

fn font(face: Face) -> &'static FontRef<'static> {
    static SERIF: OnceLock<FontRef<'static>> = OnceLock::new();
    static SANS: OnceLock<FontRef<'static>> = OnceLock::new();
    static MEDIUM: OnceLock<FontRef<'static>> = OnceLock::new();
    static SEMIBOLD: OnceLock<FontRef<'static>> = OnceLock::new();
    let (slot, bytes) = match face {
        Face::Serif => (&SERIF, SERIF_BYTES),
        Face::Sans => (&SANS, SANS_BYTES),
        Face::SansMedium => (&MEDIUM, SANS_MEDIUM_BYTES),
        Face::SansSemiBold => (&SEMIBOLD, SANS_SEMIBOLD_BYTES),
    };
    slot.get_or_init(|| FontRef::try_from_slice(bytes).expect("bundled font parses"))
}

/// Measured advance width of `text` at `px` (real advances +
/// kerning), for fitting and ellipsis decisions.
pub fn measure(face: Face, text: &str, px: f64) -> f64 {
    let scaled = font(face).as_scaled(PxScale::from(px as f32));
    let mut width = 0.0f32;
    let mut previous: Option<GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev) = previous {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    f64::from(width)
}

/// Rasterize `text` with its cap top at `y`, left edge at `x`;
/// `blend(x, y, coverage)` receives every covered pixel. Returns
/// the measured width. Coverage is hinting-free outline coverage.
pub fn draw(
    face: Face,
    x: f64,
    y: f64,
    px: f64,
    text: &str,
    blend: &mut dyn FnMut(i32, i32, f32),
) -> f64 {
    let font = font(face);
    let scale = PxScale::from(px as f32);
    let scaled = font.as_scaled(scale);
    // Callers position by cap top; glyphs position by baseline.
    let baseline = y as f32 + scaled.ascent();
    let mut cursor = x as f32;
    let mut previous: Option<GlyphId> = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev) = previous {
            cursor += scaled.kern(prev, id);
        }
        let glyph = id.with_scale_and_position(scale, point(cursor, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                blend(
                    bounds.min.x as i32 + gx as i32,
                    bounds.min.y as i32 + gy as i32,
                    coverage,
                );
            });
        }
        cursor += scaled.h_advance(id);
        previous = Some(id);
    }
    f64::from(cursor) - x
}

/// Ellipsize `text` to fit `max_width` at `px`, by measured width.
pub fn fit(face: Face, text: &str, px: f64, max_width: f64) -> String {
    if measure(face, text, px) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let candidate = format!("{out}{ch}…");
        if measure(face, &candidate, px) > max_width {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_faces_parse_and_cover_ui_text() {
        for face in [
            Face::Serif,
            Face::Sans,
            Face::SansMedium,
            Face::SansSemiBold,
        ] {
            let mut covered = 0usize;
            let width = draw(
                face,
                0.0,
                0.0,
                32.0,
                "Leech 129 MB · node_modules ›",
                &mut |_, _, c| {
                    if c > 0.0 {
                        covered += 1;
                    }
                },
            );
            assert!(width > 100.0, "{face:?} width {width}");
            assert!(covered > 200, "{face:?} covered {covered}");
        }
    }

    #[test]
    fn measure_is_monotonic_and_weight_aware() {
        let short = measure(Face::Sans, "Leech", 14.0);
        let long = measure(Face::Sans, "Leech Leech", 14.0);
        let bigger = measure(Face::Sans, "Leech", 28.0);
        assert!(long > short && bigger > short * 1.8);
        // Semibold is a real different face, not a stroke scale.
        assert_ne!(
            measure(Face::Sans, "node_modules", 12.0),
            measure(Face::SansSemiBold, "node_modules", 12.0)
        );
        assert!(measure(Face::Serif, "129 MB", 41.0) > 80.0);
    }

    #[test]
    fn fit_ellipsizes_by_measured_width() {
        let fitted = fit(
            Face::SansSemiBold,
            "a very long folder name here",
            12.0,
            60.0,
        );
        assert!(fitted.ends_with('…'));
        assert!(measure(Face::SansSemiBold, &fitted, 12.0) <= 60.0);
        assert_eq!(fit(Face::Sans, "Leech", 12.0, 200.0), "Leech");
    }
}
