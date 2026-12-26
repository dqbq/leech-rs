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
#[allow(dead_code)] // UI fallback wiring lands wave 7
pub const BENGALI_FAMILY: &str = "Noto Sans Bengali";

const SERIF_BYTES: &[u8] = include_bytes!("../assets/fonts/SourceSerif4Display-Regular.ttf");
const SANS_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const SANS_MEDIUM_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-Medium.ttf");
const SANS_SEMIBOLD_BYTES: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
const BENGALI_BYTES: &[u8] = include_bytes!("../assets/fonts/NotoSansBengali-Regular.ttf");
const BENGALI_SEMIBOLD_BYTES: &[u8] =
    include_bytes!("../assets/fonts/NotoSansBengali-SemiBold.ttf");

/// Every embedded face, for GPUI `text_system().add_fonts`.
pub fn embedded() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(SERIF_BYTES),
        Cow::Borrowed(SANS_BYTES),
        Cow::Borrowed(SANS_MEDIUM_BYTES),
        Cow::Borrowed(SANS_SEMIBOLD_BYTES),
        Cow::Borrowed(BENGALI_BYTES),
        Cow::Borrowed(BENGALI_SEMIBOLD_BYTES),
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
    Bengali,
    BengaliSemiBold,
}

/// The face that actually carries `ch`: Bengali block characters
/// route to the bundled Noto Sans Bengali (semibold when the
/// requested face is semibold), everything else stays as asked.
/// Folder names in Bengali must render in the window and in
/// `--shot`, not as `.notdef` boxes.
fn face_for(face: Face, ch: char) -> Face {
    if ('\u{0980}'..='\u{09ff}').contains(&ch) {
        match face {
            Face::SansSemiBold | Face::BengaliSemiBold => Face::BengaliSemiBold,
            _ => Face::Bengali,
        }
    } else {
        face
    }
}

fn font(face: Face) -> &'static FontRef<'static> {
    static SERIF: OnceLock<FontRef<'static>> = OnceLock::new();
    static SANS: OnceLock<FontRef<'static>> = OnceLock::new();
    static MEDIUM: OnceLock<FontRef<'static>> = OnceLock::new();
    static SEMIBOLD: OnceLock<FontRef<'static>> = OnceLock::new();
    static BENGALI: OnceLock<FontRef<'static>> = OnceLock::new();
    static BENGALI_SEMIBOLD: OnceLock<FontRef<'static>> = OnceLock::new();
    let (slot, bytes) = match face {
        Face::Serif => (&SERIF, SERIF_BYTES),
        Face::Sans => (&SANS, SANS_BYTES),
        Face::SansMedium => (&MEDIUM, SANS_MEDIUM_BYTES),
        Face::SansSemiBold => (&SEMIBOLD, SANS_SEMIBOLD_BYTES),
        Face::Bengali => (&BENGALI, BENGALI_BYTES),
        Face::BengaliSemiBold => (&BENGALI_SEMIBOLD, BENGALI_SEMIBOLD_BYTES),
    };
    slot.get_or_init(|| FontRef::try_from_slice(bytes).expect("bundled font parses"))
}

/// Measured advance width of `text` at `px` (real advances +
/// kerning), for fitting and ellipsis decisions.
pub fn measure(face: Face, text: &str, px: f64) -> f64 {
    let mut width = 0.0f32;
    let mut previous: Option<(Face, GlyphId)> = None;
    for ch in text.chars() {
        let face = face_for(face, ch);
        let scaled = font(face).as_scaled(PxScale::from(px as f32));
        let id = scaled.glyph_id(ch);
        if let Some((prev_face, prev)) = previous
            && prev_face == face
        {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        previous = Some((face, id));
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
    let scale = PxScale::from(px as f32);
    // Callers position by cap top; glyphs position by baseline.
    let baseline = y as f32 + font(face).as_scaled(scale).ascent();
    let mut cursor = x as f32;
    let mut previous: Option<(Face, GlyphId)> = None;
    for ch in text.chars() {
        let face = face_for(face, ch);
        let font = font(face);
        let scaled = font.as_scaled(scale);
        let id = scaled.glyph_id(ch);
        if let Some((prev_face, prev)) = previous
            && prev_face == face
        {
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
        previous = Some((face, id));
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
    fn bengali_folder_names_render_not_notdef() {
        // "আমার ফোল্ডার" — Bengali folder name must measure and
        // rasterize through the bundled Noto Sans Bengali.
        let text = "\u{0986}\u{09ae}\u{09be}\u{09b0} \u{09ab}\u{09cb}\u{09b2}\u{09cd}\u{09a1}\u{09be}\u{09b0}";
        let width = measure(Face::SansSemiBold, text, 14.0);
        assert!(width > 40.0, "bengali width {width}");
        let mut covered = 0usize;
        draw(Face::Sans, 0.0, 0.0, 28.0, text, &mut |_, _, c| {
            if c > 0.0 {
                covered += 1;
            }
        });
        assert!(covered > 100, "bengali covered {covered}");
        // Mixed Latin + Bengali measures wider than Latin alone.
        assert!(
            measure(Face::Sans, &format!("Projects/{text}"), 12.0)
                > measure(Face::Sans, "Projects/", 12.0)
        );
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
