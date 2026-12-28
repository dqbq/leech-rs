//! Liquid/glass material math and the 3D cutaway projection,
//! ported from upstream `liquid.blood` (the vessel shader),
//! `look.blood` (halo strength) and `flow.blood` (the affine
//! layer projection). Plain numbers only: no GPUI types, so the UI
//! and the CPU rasterizer share one source of constants.
//!
//! Colours are linear-light [`Rgba`] floats, matching the shader.
//! [`Rgba::from_hex`] decodes an sRGB `0xRRGGBB` tint to linear and
//! [`Rgba::to_bgra`] encodes back with the sRGB transfer curve;
//! that round trip is the documented approximation — the shader's
//! tonemapping and dithering are not reproduced, so a converted
//! colour is close to, not pixel-identical with, the GPU material.

use std::f64::consts::PI;

use super::treemap::Rect;

/// Which material a tile is painted with. Upstream picks liquid
/// when the platform shader is available and flat otherwise; the
/// 3D cutaway is a separate view over the same layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MaterialMode {
    #[default]
    Flat,
    Liquid,
    ThreeD,
}

impl MaterialMode {
    /// Parse a `--render` MODE argument. `flow` and `intro` are
    /// upstream's scripted visits, which render through the liquid
    /// shader, so they select [`MaterialMode::Liquid`]; the
    /// scripted actions themselves are not ported. Matching is
    /// exact and case-sensitive, as upstream's mode match is:
    /// `FLOW`, `Liquid` and every other unknown word return
    /// `None` (upstream falls through to the default script;
    /// callers here fall back to flat or route the visit).
    pub fn parse_mode_arg(arg: &str) -> Option<Self> {
        match arg {
            "" | "flat" => Some(Self::Flat),
            "liquid" | "flow" | "intro" => Some(Self::Liquid),
            "3d" | "three-d" | "threed" => Some(Self::ThreeD),
            _ => None,
        }
    }
}

/// A linear-light colour. Channels may exceed 1.0 before encoding
/// (the shader adds glow on top of the base colour).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::new(r, g, b, 1.0)
    }

    /// Decode an sRGB `0xRRGGBB` tint to linear light.
    pub fn from_hex(hex: u32) -> Self {
        let channel = |shift: u32| srgb_to_linear(((hex >> shift) & 0xff) as f32 / 255.0);
        Self::rgb(channel(16), channel(8), channel(0))
    }

    /// Encode to an opaque BGRA pixel, clamping each channel.
    /// Alpha is written as 255: frames are opaque.
    pub fn to_bgra(self) -> [u8; 4] {
        [
            linear_to_srgb_u8(self.b),
            linear_to_srgb_u8(self.g),
            linear_to_srgb_u8(self.r),
            255,
        ]
    }

    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self::new(
            self.r + (other.r - self.r) * t,
            self.g + (other.g - self.g) * t,
            self.b + (other.b - self.b) * t,
            self.a + (other.a - self.a) * t,
        )
    }

    /// Multiply the colour channels (not alpha) by `factor`.
    pub fn scaled(self, factor: f32) -> Self {
        Self::new(self.r * factor, self.g * factor, self.b * factor, self.a)
    }

    /// Add another colour's channels (glow is additive upstream).
    pub fn plus(self, other: Self) -> Self {
        Self::new(self.r + other.r, self.g + other.g, self.b + other.b, self.a)
    }
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb_u8(value: f32) -> u8 {
    let value = value.clamp(0.0, 1.0);
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Smoothstep between `edge0` and `edge1`, as in the shader.
pub fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge1 <= edge0 {
        return if value >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Default dry glass tint (`GLASS` upstream).
pub const GLASS_TINT: u32 = 0x392e35;

/// Dry tile tint by file extension (`file_tint` upstream). Colour
/// is only a display hint; it never decides cleanup eligibility.
/// Folders and unknown extensions get [`GLASS_TINT`].
pub fn dry_tint(name: &str) -> u32 {
    let Some(dot) = name.rfind('.') else {
        return GLASS_TINT;
    };
    if dot == 0 || dot + 1 == name.len() {
        return GLASS_TINT;
    }
    let ext = name[dot + 1..].to_ascii_lowercase();
    match ext.as_str() {
        "mov" | "mp4" | "m4v" | "mkv" | "avi" | "webm" => 0x45223b,
        "jpg" | "jpeg" | "heic" | "png" | "gif" | "webp" | "svg" | "raw" | "dng" | "tif"
        | "tiff" | "psd" => 0x583039,
        "mp3" | "m4a" | "wav" | "flac" | "ogg" | "aac" | "aiff" => 0x403353,
        "zip" | "tar" | "gz" | "xz" | "bz2" | "zst" | "7z" | "rar" | "dmg" | "iso" => 0x5e4432,
        "pdf" | "txt" | "md" | "rtf" | "doc" | "docx" | "pages" | "xlsx" | "pptx" => 0x514042,
        _ => GLASS_TINT,
    }
}

/// One stop of a vertical gradient; `at` is 0 at the top, 1 at
/// the bottom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    pub at: f32,
    pub color: Rgba,
}

/// Glass gradient stops derived from a dry tint: light catches the
/// top of the vessel and the bottom falls off into shadow. The
/// shader builds this from noise and rim terms; three stops are
/// the CPU/UI approximation of the same falloff.
pub fn glass_stops(tint: u32) -> [GradientStop; 3] {
    let base = Rgba::from_hex(tint);
    [
        GradientStop {
            at: 0.0,
            color: base.scaled(1.9).plus(Rgba::rgb(0.012, 0.009, 0.010)),
        },
        GradientStop {
            at: 0.55,
            color: base.scaled(1.15),
        },
        GradientStop {
            at: 1.0,
            color: base.scaled(0.45),
        },
    ]
}

/// Sample a gradient at `t` in `0.0..=1.0` (clamped), linearly
/// between neighbouring stops. An empty slice is transparent
/// black; a single stop is constant.
pub fn sample_gradient(stops: &[GradientStop], t: f32) -> Rgba {
    let Some(first) = stops.first() else {
        return Rgba::new(0.0, 0.0, 0.0, 0.0);
    };
    let t = t.clamp(0.0, 1.0);
    if t <= first.at {
        return first.color;
    }
    for pair in stops.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if t <= b.at {
            let span = (b.at - a.at).max(f32::EPSILON);
            return a.color.lerp(b.color, (t - a.at) / span);
        }
    }
    stops[stops.len() - 1].color
}

/// The gap between the surface of a full vessel and its lid, so
/// the surface always shows (`air` upstream). Short vessels have
/// none and fill to the brim.
pub fn air_gap(height: f64) -> f64 {
    if height < 30.0 {
        0.0
    } else {
        (height * 0.10).min(24.0)
    }
}

/// How far the far edge of the surface sits above the front edge,
/// before the shader clamps it to the room available (`lip`).
pub fn lip_offset(width: f64) -> f64 {
    (width * 0.018 + 2.2).clamp(1.0, 7.0)
}

/// Bends a wave softly before it reaches the lid (up) or the
/// floor (down): `most * tanh(s / most)` where `most` is the
/// room in the direction of `s`, at least 0.01 (shader `held`).
pub fn held(s: f64, up: f64, down: f64) -> f64 {
    let most = (if s < 0.0 { up } else { down }).max(0.01);
    most * (s / most).tanh()
}

/// How far the surface at `x` lies below its level (shader
/// `swell`): the three standing wave modes plus the stir terms.
/// `turn` is in turns of the 8-second clock, so every stir wave
/// does a whole number of turns and the clock can wrap; `seed`
/// is the tile's seed bits (`top % 32` upstream).
pub fn swell(x: f64, width: f64, wave: [f64; 3], stir: f64, seed: f64, turn: f64) -> f64 {
    if width <= 0.0 {
        return 0.0;
    }
    let k = PI * x / width;
    let mut s = wave[0] * k.cos() + wave[1] * (2.0 * k).cos() + wave[2] * (3.0 * k).cos();
    let a = 2.0 * PI * turn;
    s += stir
        * (2.1 * (x * 0.043 + 3.0 * a + seed).sin()
            + 1.3 * (x * 0.097 - 5.0 * a + seed * 2.3).sin()
            + 0.6 * (x * 0.21 + 8.0 * a + seed * 4.1).sin());
    s
}

/// Bloat share of a cell: how full its vessel is.
pub fn level_of(bloat_bytes: u64, bytes: u64) -> f64 {
    if bytes == 0 {
        0.0
    } else {
        (bloat_bytes as f64 / bytes as f64).clamp(0.0, 1.0)
    }
}

/// Vessel geometry for one tile, in points relative to its rect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vessel {
    /// Bloat share, `0.0..=1.0`.
    pub level: f64,
    /// Lid gap at full level (see [`air_gap`]).
    pub air: f64,
    /// Far-edge surface offset (see [`lip_offset`]).
    pub lip: f64,
    /// Surface distance from the tile top at rest (`top` in the
    /// shader). A brim-full short vessel reports -40: the
    /// surface is pushed off-tile so no face band shows.
    pub surface_y: f64,
    /// Liquid depth below the surface.
    pub depth: f64,
    /// Full to the brim: level near 1 with no air gap.
    pub brim: bool,
}

impl Vessel {
    pub fn new(width: f64, height: f64, bloat_bytes: u64, bytes: u64) -> Self {
        Self::with_level(width, height, level_of(bloat_bytes, bytes))
    }

    pub fn with_level(width: f64, height: f64, level: f64) -> Self {
        let level = if level.is_nan() {
            0.0
        } else {
            level.clamp(0.0, 1.0)
        };
        let air = air_gap(height);
        let brim = level > 0.985 && air == 0.0;
        // Shader `top`: brim pushes the surface off-tile;
        // otherwise the level line, never above the air gap.
        // (No clamp to the floor: level 0 puts it at `height`.)
        let surface_y = if brim {
            -40.0
        } else {
            (height * (1.0 - level)).max(air)
        };
        // Shader `lip`: the width term, clamped to the room the
        // held wave has (`up`/`below`), and zero at the brim.
        let up = surface_y * 0.85;
        let below = ((height - surface_y) * 0.6).min(60.0);
        let lip = if brim {
            0.0
        } else {
            lip_offset(width).min(up.min(below))
        };
        Self {
            level,
            air,
            lip,
            surface_y,
            depth: (height - surface_y.max(0.0)).max(0.0),
            brim,
        }
    }

    /// Front and back surface edges at `x` points from the left
    /// edge, exact shader geometry: the pointer `wake` at
    /// `contact` (a width fraction) plus [`swell`], both bent
    /// by [`held`] into the room above/below the level line;
    /// the back edge samples the swell 23 points over at 0.8
    /// strength with seed + 1.7, sits one `lip` above, and is
    /// never closer than `0.4 * lip` to the front. At the brim
    /// both edges are the off-tile surface. `turn` is turns of
    /// the 8-second clock; pass a frozen turn for stills.
    #[allow(clippy::too_many_arguments)]
    pub fn surface_at(
        &self,
        x: f64,
        width: f64,
        height: f64,
        wave: [f64; 3],
        stir: f64,
        seed: f64,
        turn: f64,
        contact: f64,
    ) -> (f64, f64) {
        if self.brim {
            return (self.surface_y, self.surface_y);
        }
        let top = self.surface_y;
        let up = top * 0.85;
        let below = ((height - top) * 0.6).min(60.0);
        let dx = (x - contact * width) / (width * 0.11).clamp(10.0, 48.0);
        let wake = (19.0f64).min(height * 0.09) * stir * (1.0 - dx * dx) * (-0.5 * dx * dx).exp();
        let front = top + held(wake + swell(x, width, wave, stir, seed, turn), up, below);
        let back = top - self.lip
            + held(
                wake * 0.78
                    + swell(
                        x + 23.0,
                        width,
                        [wave[0] * 0.8, wave[1] * 0.8, wave[2] * 0.8],
                        stir * 0.8,
                        seed + 1.7,
                        turn,
                    ),
                up,
                below,
            );
        (front, back.min(front - 0.4 * self.lip))
    }

    /// Depth the wave physics sees: at least a point, so rates
    /// stay finite in an empty vessel (`depth_now` upstream).
    pub fn wave_depth(&self, height: f64) -> f64 {
        (height * self.level - self.air).max(1.0)
    }
}

/// Amplitudes of the three stir waves, in points (`swell`).
pub const WAVE_AMPLITUDES: [f64; 3] = [2.1, 1.3, 0.6];

/// Surface displacement at `x` points from the left edge of a
/// vessel `width` wide, from the three standing modes
/// `cos(n * pi * x / width)` with amplitudes `amps` (the cell's
/// wave state). Positive is below the rest surface. The result is
/// bounded by the sum of the absolute amplitudes.
pub fn wave_y(x: f64, width: f64, amps: [f64; 3]) -> f64 {
    if width <= 0.0 {
        return 0.0;
    }
    amps.iter()
        .enumerate()
        .map(|(n, amp)| amp * (((n + 1) as f64) * PI * x / width).cos())
        .sum()
}

/// Stirred surface displacement: the stir terms of [`swell`]
/// at seed/turn zero, scaled by `stir` in `0.0..=1.0`.
/// Bounded by `4.0 * stir` points. Prefer
/// [`Vessel::surface_at`] for the full held geometry.
pub fn stir_wave_y(x: f64, width: f64, stir: f64) -> f64 {
    swell(x, width, [0.0; 3], stir.clamp(0.0, 1.0), 0.0, 0.0)
}

/// Liquid colours by depth, linear light (`fresh` / `rich` /
/// `deep` in the vessel shader).
pub const LIQUID_FRESH: Rgba = Rgba::rgb(0.86, 0.018, 0.030);
pub const LIQUID_RICH: Rgba = Rgba::rgb(0.42, 0.0040, 0.014);
pub const LIQUID_DEEP: Rgba = Rgba::rgb(0.050, 0.0009, 0.0042);

/// How far down the depth gradient reaches in a vessel `height`
/// points tall (`reach` in the shader).
pub fn liquid_reach(height: f32) -> f32 {
    (height * 0.9).clamp(40.0, 420.0)
}

/// Liquid colour `sunk` points below the surface, over a gradient
/// reaching `reach` points. Fresh at the skin, deep at the floor.
pub fn liquid_color(sunk: f32, reach: f32) -> Rgba {
    let reach = reach.max(1.0);
    let sunk = sunk.max(0.0);
    LIQUID_FRESH
        .lerp(LIQUID_RICH, smoothstep(0.0, reach * 0.42, sunk))
        .lerp(LIQUID_DEEP, smoothstep(reach * 0.22, reach, sunk))
}

/// The bright skin on the far surface band: `across` runs 0 at the
/// back edge to 1 at the front edge (`skin` in the shader).
pub fn skin_color(across: f32) -> Rgba {
    Rgba::rgb(0.36, 0.016, 0.020).lerp(Rgba::rgb(1.0, 0.215, 0.150), across)
}

/// Glow just below the surface, added to the liquid colour:
/// a tight term plus a broader one (`exp(-sunk / 2.2)` and
/// `exp(-sunk / 9)` at rest; the shader widens the second with
/// surface detail).
pub fn skin_glow(sunk: f32) -> Rgba {
    skin_glow_fine(sunk, 0.0)
}

/// [`skin_glow`] with the shader's surface-detail term: the
/// broad glow widens from 9 to 17 points as `fine`
/// (`smoothstep(9, 34, small)`) goes 0 to 1.
pub fn skin_glow_fine(sunk: f32, fine: f32) -> Rgba {
    let sunk = sunk.max(0.0);
    let fine = fine.clamp(0.0, 1.0);
    Rgba::rgb(0.62, 0.080, 0.055)
        .scaled((-sunk / 2.2).exp())
        .plus(Rgba::rgb(0.20, 0.012, 0.010).scaled((-sunk / (9.0 + 8.0 * fine)).exp()))
}

/// Surface detail factor by smaller side (shader `fine`).
pub fn fine_factor(small: f32) -> f32 {
    smoothstep(9.0, 34.0, small)
}

/// Vessel corner radius, exact shader rule: a group frame caps
/// at 11 (outer) or 7 points and a fifth of the small side; a
/// wet vessel at 7 and 0.24 of it; dry glass at 14 and a fifth.
pub fn vessel_radius_for(width: f64, height: f64, level: f64, group: bool, outer: bool) -> f64 {
    let small = width.min(height).max(0.0);
    if group {
        (if outer { 11.0f64 } else { 7.0 }).min(small * 0.2)
    } else if level > 0.0015 {
        (small * 0.24).min(7.0)
    } else {
        (small * 0.20).min(14.0)
    }
}

/// Glow the surface throws into the air above it, `over` points
/// above the back edge in a vessel whose smaller side is `small`.
pub fn air_glow(over: f32, small: f32) -> Rgba {
    let falloff = (-over.max(0.0) / (7.0 + small.max(0.0) * 0.05)).exp();
    Rgba::rgb(0.110, 0.0060, 0.0072).scaled(falloff)
}

/// How much the liquid darkens against the glass wall, `inset`
/// points from the edge of a vessel whose smaller side is `small`
/// (`wall` in the shader: thick in the middle, thin at the glass).
/// Returns the multiplier to apply, `0.565..=1.0`.
pub fn wall_factor(inset: f32, small: f32) -> f32 {
    let wall = (-inset.max(0.0) / (3.0 + small.max(0.0) * 0.045)).exp();
    1.0 - 0.58 * wall * 0.75
}

/// Vein/highlight falloff with distance from a lit vein or touch
/// point, in points. The shader's touch light decays as
/// `exp(-dist * 0.016)`; vein webs use the same exponential shape
/// at a tighter scale, exposed through `rate`.
pub fn vein_falloff(distance: f32, rate: f32) -> f32 {
    (-distance.max(0.0) * rate.max(0.0)).exp()
}

/// How far a halo reaches around its vessel, in points (`REACH`).
pub const HALO_REACH: f64 = 34.0;

/// Halo strength for a vessel (`look.blood`): fades with the
/// layer alpha and the cell's fade-in, grows with level and with
/// the smaller side up to 90 points.
pub fn halo_strength(alpha: f64, seen: f64, level: f64, width: f64, height: f64) -> f64 {
    let size = (width.min(height) / 90.0).clamp(0.0, 1.0);
    0.48 * alpha.clamp(0.0, 1.0)
        * seen.clamp(0.0, 1.0)
        * (0.25 + 0.75 * level.clamp(0.0, 1.0))
        * (0.30 + 0.70 * size)
}

/// Default 3D turn (`Flow.turn` upstream), clamped to
/// `-0.5..=0.5` wherever it is used.
pub const DEFAULT_TURN: f64 = 0.37;

pub fn clamp_turn(turn: f64) -> f64 {
    if turn.is_nan() {
        DEFAULT_TURN
    } else {
        turn.clamp(-0.5, 0.5)
    }
}

/// Clamp `value` into `min..=max` without ever panicking.
///
/// `f64::clamp` panics when `min > max` or either bound is NaN.
/// Layout-derived bounds can invert on tiny tiles: the v0.3.0
/// startup crash was a liquid surface clamped into
/// `rect.y + 1.0 ..= rect.y + rect.h - 1.0` on a tile whose inner
/// height was 1.91pt, so min (741.226) exceeded max (741.137).
/// Inverted bounds collapse to `min`; NaN value/bounds fall back
/// to the finite bound, or 0.0 when nothing is finite. Every
/// clamp with computed (non-literal) bounds goes through here.
pub fn clamp_range(value: f64, min: f64, max: f64) -> f64 {
    if min.is_nan() && max.is_nan() {
        return if value.is_nan() { 0.0 } else { value };
    }
    if min.is_nan() {
        return if value.is_nan() { max } else { value.min(max) };
    }
    if max < min {
        return min;
    }
    if max.is_nan() {
        return if value.is_nan() { min } else { value.max(min) };
    }
    if value.is_nan() {
        min
    } else {
        value.clamp(min, max)
    }
}

/// A 2D point in points.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// One layer's affine projection in the 3D cutaway (`Plane`
/// upstream): the layer's flat map is carried onto `at`, sheared
/// by `skew`/`slope` and raised by `lift`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Projection {
    pub at: Rect,
    pub skew: f64,
    pub slope: f64,
    pub lift: f64,
}

impl Projection {
    /// The identity projection onto `at`: no shear, no lift.
    pub fn flat(at: Rect) -> Self {
        Self {
            at,
            skew: 0.0,
            slope: 0.0,
            lift: 0.0,
        }
    }

    /// Project a point given in flat-map coordinates (`full` is
    /// the flat map rect the layout was computed in).
    pub fn project(&self, full: Rect, x: f64, y: f64) -> Point {
        let dx = ((x - full.x) / full.w.max(1.0) - 0.5) * self.at.w;
        let dy = ((y - full.y) / full.h.max(1.0) - 0.5) * self.at.h;
        Point::new(
            self.at.x + self.at.w * 0.5 + dx + dy * self.skew,
            self.at.y + self.at.h * 0.5 + dy - dx * self.slope - self.lift,
        )
    }

    /// Inverse of [`Projection::project`]: a screen point back to
    /// flat-map coordinates, for hit testing. The transform is
    /// affine, so invert it once per layer, not per cell.
    pub fn unproject(&self, full: Rect, x: f64, y: f64) -> Point {
        let dx = x - self.at.x - self.at.w * 0.5;
        let dy = y - self.at.y - self.at.h * 0.5 + self.lift;
        let det = 1.0 + self.skew * self.slope;
        Point::new(
            full.x + (0.5 + (dx - self.skew * dy) / det / self.at.w.max(1.0)) * full.w,
            full.y + (0.5 + (dy + self.slope * dx) / det / self.at.h.max(1.0)) * full.h,
        )
    }

    /// Project a flat-map rect's corners, in order: top-left,
    /// top-right, bottom-right, bottom-left.
    pub fn project_rect(&self, full: Rect, rect: Rect) -> [Point; 4] {
        [
            self.project(full, rect.x, rect.y),
            self.project(full, rect.x + rect.w, rect.y),
            self.project(full, rect.x + rect.w, rect.y + rect.h),
            self.project(full, rect.x, rect.y + rect.h),
        ]
    }
}

/// Where layer `layer` of `layers` sits when fully spread, over a
/// map of `map` points (`App.plane` upstream): a gutter on the
/// left, each layer a slot of the height, tiles 81% of the width
/// and 49% of the slot. Layer 0 is the bottom layer.
pub fn layer_target(map: Rect, layer: usize, layers: usize) -> Rect {
    let layers = layers.max(1) as f64;
    let slot = ((map.h - 44.0) / layers).max(0.0);
    let gutter = if map.w > 720.0 { 125.0 } else { 82.0 };
    let tw = ((map.w - gutter) * 0.81).max(0.0);
    let th = (slot * 0.49).max(0.0);
    let x = map.x + gutter + (map.w - gutter - tw) * 0.5;
    let y = map.y + map.h - 16.0 - slot * (layer as f64 + 0.5) - th * 0.5;
    Rect::new(x, y, tw, th)
}

/// Maps `rect` the way `from` maps onto `to` (upstream
/// `carry`): the anchor-chain interpolation of the cutaway.
pub fn carry(rect: Rect, from: Rect, to: Rect) -> Rect {
    let sx = to.w / from.w.max(f64::EPSILON);
    let sy = to.h / from.h.max(f64::EPSILON);
    Rect::new(
        to.x + (rect.x - from.x) * sx,
        to.y + (rect.y - from.y) * sy,
        rect.w * sx,
        rect.h * sy,
    )
}

/// The projection for one layer at spread `spread` in `0.0..=1.0`
/// (eased with smoothstep) and `turn` in `-0.5..=0.5`, with no
/// anchor chain. See [`layer_projection_anchored`].
pub fn layer_projection(
    map: Rect,
    layer: usize,
    layers: usize,
    spread: f64,
    turn: f64,
) -> Projection {
    layer_projection_anchored(map, layer, layers, spread, turn, &[])
}

/// [`layer_projection`] with the anchor chain: `anchors[j]` is
/// layer `j`'s branch rect in flat-map coordinates, for
/// `j < layer`. The flat end of the interpolation is the map
/// carried through each anchor in turn (upstream `App.plane`:
/// `flat = carry(layers[j].anchor, map_rect, flat)`), so a
/// deeper layer folds out of the branch tile it came from
/// instead of out of the whole map. At spread 0 this is that
/// carried rect; projected edges interpolate, not angles, so
/// a tall map does not overshoot halfway through.
pub fn layer_projection_anchored(
    map: Rect,
    layer: usize,
    layers: usize,
    spread: f64,
    turn: f64,
    anchors: &[Rect],
) -> Projection {
    let spread = if spread.is_nan() {
        0.0
    } else {
        spread.clamp(0.0, 1.0)
    };
    let k = spread * spread * (3.0 - 2.0 * spread);
    let target = layer_target(map, layer, layers);
    let mut flat = map;
    for anchor in anchors.iter().take(layer) {
        flat = carry(*anchor, map, flat);
    }
    let at = Rect::new(
        flat.x + (target.x - flat.x) * k,
        flat.y + (target.y - flat.y) * k,
        flat.w + (target.w - flat.w) * k,
        flat.h + (target.h - flat.h) * k,
    );
    let slot = (map.h - 44.0) / layers.max(1) as f64;
    let turn = clamp_turn(turn);
    Projection {
        at,
        skew: k * turn * target.w * 0.43 / at.h.max(1.0),
        slope: k * turn * target.h * 1.48 / at.w.max(1.0),
        lift: k * 13.0_f64.min(slot * 0.07),
    }
}

/// Which face of an extruded tile a polygon is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceKind {
    Roof,
    /// The side facing the viewer vertically (top or bottom edge).
    SideA,
    /// The side facing the viewer horizontally (left or right).
    SideB,
}

/// Shading multiplier per face: the roof catches the light, the
/// sides fall off. Always roof > side A > side B.
pub fn face_shade(face: FaceKind) -> f32 {
    match face {
        FaceKind::Roof => 1.0,
        FaceKind::SideA => 0.72,
        FaceKind::SideB => 0.52,
    }
}

/// An extruded tile: the roof polygon plus the two visible side
/// polygons, each four points in order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxFaces {
    pub roof: [Point; 4],
    pub side_a: [Point; 4],
    pub side_b: [Point; 4],
}

impl BoxFaces {
    /// Faces in paint order: sides first, roof last.
    pub fn paint_order(&self) -> [(FaceKind, [Point; 4]); 3] {
        [
            (FaceKind::SideB, self.side_b),
            (FaceKind::SideA, self.side_a),
            (FaceKind::Roof, self.roof),
        ]
    }

    /// The face under a point, roof first: a point on the roof is
    /// the tile, sides only catch what the roof misses.
    pub fn hit(&self, x: f64, y: f64) -> Option<FaceKind> {
        if point_in_polygon(&self.roof, x, y) {
            Some(FaceKind::Roof)
        } else if point_in_polygon(&self.side_a, x, y) {
            Some(FaceKind::SideA)
        } else if point_in_polygon(&self.side_b, x, y) {
            Some(FaceKind::SideB)
        } else {
            None
        }
    }
}

/// Extrude `rect` by `depth` points under `turn`: the roof shifts
/// up by the depth and sideways with the turn, and the two sides
/// facing the viewer connect roof to base. Depth 0 collapses the
/// sides onto the roof edges.
pub fn extruded_faces(rect: Rect, depth: f64, turn: f64) -> BoxFaces {
    extrude_polygon(
        [
            Point::new(rect.x, rect.y),
            Point::new(rect.x + rect.w, rect.y),
            Point::new(rect.x + rect.w, rect.y + rect.h),
            Point::new(rect.x, rect.y + rect.h),
        ],
        depth,
        turn,
    )
}

/// Extrude a four-corner base (top-left, top-right, bottom-right,
/// bottom-left — a projected rect keeps its shear this way) by
/// `depth` points under `turn`. See [`extruded_faces`].
pub fn extrude_polygon(base: [Point; 4], depth: f64, turn: f64) -> BoxFaces {
    let depth = depth.max(0.0);
    let turn = clamp_turn(turn);
    let offset = Point::new(depth * turn * 1.4, -depth);
    let roof = base.map(|p| Point::new(p.x + offset.x, p.y + offset.y));
    // Roof above the base: the bottom edge's side shows. Roof
    // shifted right: the left edge's side shows, and vice versa.
    let side_a = [base[3], base[2], roof[2], roof[3]];
    let side_b = if offset.x >= 0.0 {
        [base[0], base[3], roof[3], roof[0]]
    } else {
        [base[1], base[2], roof[2], roof[1]]
    };
    BoxFaces {
        roof,
        side_a,
        side_b,
    }
}

/// Slab thickness for a cutaway cell (upstream `cutaway`):
/// depth-0 cells take the layer's whole `lift`; deeper cells
/// take `min(lift, projected_h * 0.30)`. This is the one
/// thickness rule — painters must not invent their own depth
/// from cell size or group-ness.
pub fn slab_thickness(depth: u32, lift: f64, projected_h: f64) -> f64 {
    let lift = lift.max(0.0);
    if depth == 0 {
        lift
    } else {
        lift.min((projected_h * 0.30).max(0.0))
    }
}

/// The slab under a projected roof: the roof is exactly the
/// projected rect corners, and the two visible sides are its
/// vertical sweep down by `thickness` (shader flow roof:
/// "vertical sweep of the roof gives the two visible side
/// faces") — the bottom edge's face, plus the left edge's
/// face when `skew` is positive, the right edge's when
/// negative. No sideways roof shift: the shear already lives
/// in the projected corners.
pub fn slab_faces(roof: [Point; 4], thickness: f64, skew: f64) -> BoxFaces {
    let thickness = thickness.max(0.0);
    let base = roof.map(|p| Point::new(p.x, p.y + thickness));
    let side_a = [base[3], base[2], roof[2], roof[3]];
    let side_b = if skew >= 0.0 {
        [base[0], base[3], roof[3], roof[0]]
    } else {
        [base[1], base[2], roof[2], roof[1]]
    };
    BoxFaces {
        roof,
        side_a,
        side_b,
    }
}

/// Point-in-polygon by ray casting; points on an edge count as
/// inside, so neighbouring tiles share borders without gaps.
pub fn point_in_polygon(polygon: &[Point], x: f64, y: f64) -> bool {
    if polygon.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let (a, b) = (polygon[i], polygon[j]);
        if on_segment(a, b, x, y) {
            return true;
        }
        if (a.y > y) != (b.y > y) {
            let cross_x = a.x + (y - a.y) * (b.x - a.x) / (b.y - a.y);
            if x < cross_x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn on_segment(a: Point, b: Point, x: f64, y: f64) -> bool {
    let cross = (x - a.x) * (b.y - a.y) - (y - a.y) * (b.x - a.x);
    let length = ((b.x - a.x).powi(2) + (b.y - a.y).powi(2)).sqrt();
    cross.abs() <= 1e-9 * length.max(1.0)
        && x >= a.x.min(b.x) - 1e-9
        && x <= a.x.max(b.x) + 1e-9
        && y >= a.y.min(b.y) - 1e-9
        && y <= a.y.max(b.y) + 1e-9
}

/// Front-most extruded tile under a point: boxes later in the
/// list paint over earlier ones, so hit order is the inverse of
/// paint order.
pub fn hit_test_boxes(boxes: &[BoxFaces], x: f64, y: f64) -> Option<(usize, FaceKind)> {
    boxes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, faces)| faces.hit(x, y).map(|face| (index, face)))
}

/// Window/panel palette from upstream `look.blood`, shared by the
/// GPUI view and the CPU `--shot` renderer so both paint the same
/// near-black/bone/blood scheme.
pub const BG_HEX: u32 = 0x0b0809;
pub const BONE_HEX: u32 = 0xf4eae4;
pub const FRESH_HEX: u32 = 0xd8152d;
pub const DEEP_HEX: u32 = 0x4a0410;
pub const SOLID_HEX: u32 = 0x1a1416;
pub const LIFTED_HEX: u32 = 0x2a2123;
/// Selected pill fill / its hover (`control` upstream).
pub const PILL_ON_HEX: u32 = 0x513339;
pub const PILL_ON_HOVER_HEX: u32 = 0x624046;
/// Search field border at rest; category bar gradient ends; tube
/// keep/red/border (`look.blood`).
pub const SEARCH_BORDER_HEX: u32 = 0x392c2e;
pub const CATEGORY_FROM_HEX: u32 = 0x5a0714;
pub const CATEGORY_TO_HEX: u32 = 0xb81128;
pub const TUBE_KEEP_HEX: u32 = 0x6b5a58;
pub const TUBE_RED_HEX: u32 = 0xf0223c;
pub const TUBE_BORDER_HEX: u32 = 0x382c2e;

/// Deterministic per-tile seed (FNV-1a over the path/name), so a
/// tile's marble veins are stable across frames and runs.
pub fn seed_of(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Small deterministic PRNG step (splitmix64) for vein walks.
pub fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// `next_random` folded to `0.0..1.0`.
pub fn random01(state: &mut u64) -> f64 {
    (next_random(state) >> 11) as f64 / (1u64 << 53) as f64
}

/// The shader hash multiplier, ported exactly: the classic
/// `fract(sin(n) * 43758.5453)` hash. The excess precision over
/// f32 is the shader's own constant; rounding it would change
/// every hashed value, so it stays as written upstream.
#[allow(clippy::excessive_precision)]
const SHADER_HASH_MULTIPLIER: f32 = 43758.5453;

/// Shader `hash1`: `fract(sin(n * 127.1) * 43758.5453)`.
pub fn hash1(n: f32) -> f32 {
    let v = (n * 127.1).sin() * SHADER_HASH_MULTIPLIER;
    v - v.floor()
}

fn hash2(x: f32, y: f32) -> f32 {
    let v = (x * 127.1 + y * 311.7).sin() * SHADER_HASH_MULTIPLIER;
    v - v.floor()
}

/// Gradient noise around 0.5 (shader `noise2`): value noise
/// would show its square grid in a large vessel. Quintic
/// interpolation of hashed unit gradients.
pub fn gradient_noise(x: f32, y: f32) -> f32 {
    let (ix, iy) = (x.floor(), y.floor());
    let (fx, fy) = (x - ix, y - iy);
    let quintic = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let (kx, ky) = (quintic(fx), quintic(fy));
    let grad = |gx: f32, gy: f32, dx: f32, dy: f32| {
        let angle = 2.0 * std::f32::consts::PI * hash2(gx, gy);
        angle.cos() * dx + angle.sin() * dy
    };
    let low = grad(ix, iy, fx, fy) * (1.0 - kx) + grad(ix + 1.0, iy, fx - 1.0, fy) * kx;
    let high = grad(ix, iy + 1.0, fx, fy - 1.0) * (1.0 - kx)
        + grad(ix + 1.0, iy + 1.0, fx - 1.0, fy - 1.0) * kx;
    0.5 + 0.75 * (low * (1.0 - ky) + high * ky)
}

/// The turned coordinates of the shader web: `(0.8x + 0.6y,
/// 0.8y - 0.6x)`.
pub fn turned(x: f32, y: f32) -> (f32, f32) {
    (0.8 * x + 0.6 * y, 0.8 * y - 0.6 * x)
}

/// The dry-glass web field at a point (shader vessel dry
/// branch), with the exact coefficients.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarbleWeb {
    /// `exp(-trunk*50) + 0.47*exp(-branch*72)*saturate(1-3.8*trunk)`.
    pub web: f32,
    /// Distance of the warped trunk field from its level.
    pub trunk: f32,
    /// The mist field the pools shade by.
    pub mist: f32,
}

/// Sample the web: `seed` is the tile seed bits (`top % 32`
/// upstream, added to both coordinates), `x`/`y` points from
/// the tile's top-left, `small` the tile's smaller side. The
/// density is `min(0.010, 3.2/small)` per point — absolute on
/// large tiles, coarsening only on small ones — and the warp
/// is `g + 0.74*(haze, mist)`.
pub fn marble_web(seed: f32, x: f32, y: f32, small: f32) -> MarbleWeb {
    let density = 0.010f32.min(3.2 / small.max(1.0));
    let (gx, gy) = (x * density + seed, y * density + seed);
    let haze = gradient_noise(gx, gy);
    let (tx, ty) = turned(gx, gy);
    let mist = gradient_noise(tx * 2.1 + 0.6 * haze, ty * 2.1 + 0.6 * haze);
    let (vx, vy) = (gx + 0.74 * haze, gy + 0.74 * mist);
    let trunk = (gradient_noise(vx * 1.52, vy * 1.52) + 0.13 * gradient_noise(vx * 4.8, vy * 4.8)
        - 0.56)
        .abs();
    let (bx, by) = turned(vx, vy);
    let branch = (gradient_noise(bx * 2.78, by * 2.78) - 0.46).abs();
    let web =
        (-trunk * 50.0).exp() + 0.47 * (-branch * 72.0).exp() * (1.0 - 3.8 * trunk).clamp(0.0, 1.0);
    MarbleWeb { web, trunk, mist }
}

/// Detail fade of the dry web (shader `detail`): branches fade
/// under labels and disappear on small tiles.
pub fn detail_fade(small: f32, y: f32) -> f32 {
    smoothstep(25.0, 120.0, small) * smoothstep(15.0, 62.0, y)
}

/// Marble vein field for one tile: `0.0` in the pools between
/// veins, approaching `1.0` on a vein crest — the exact
/// [`marble_web`] field, clamped. `seed` folds to its low 5
/// bits like the shader's seed; `x`/`y` are points from the
/// tile's top-left; `scale` is points per noise cell at the
/// absolute density (100 matches `pos * 0.010`; smaller scales
/// coarsen as on a small tile). Deterministic per tile seed.
pub fn marble_vein(seed: u64, x: f32, y: f32, scale: f32) -> f32 {
    let small = 3.2 * scale.max(1.0);
    marble_web((seed % 32) as f32, x, y, small)
        .web
        .clamp(0.0, 1.0)
}

/// Pool shading of the same field: the mist the dry web shades
/// by (`0.72 + mist * 0.6` in the shader), roughly `0.0..1.0`.
pub fn marble_pool(seed: u64, x: f32, y: f32, scale: f32) -> f32 {
    let small = 3.2 * scale.max(1.0);
    marble_web((seed % 32) as f32, x, y, small)
        .mist
        .clamp(0.0, 1.0)
}

/// One wandering vein polyline across a tile, in tile-local
/// points, for stroke-based painters (GPUI canvas) that cannot
/// sample [`marble_vein`] per pixel. The walk is seeded, smoothed
/// by construction (heading changes are small), and clamped
/// inside the tile inset so strokes never spill over the rim.
pub fn vein_polyline(seed: u64, width: f64, height: f64, index: usize) -> Vec<Point> {
    if width < 8.0 || height < 8.0 {
        return Vec::new();
    }
    let mut state = seed ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let horizontal = random01(&mut state) < 0.72;
    let steps = 14usize;
    let mut points = Vec::with_capacity(steps + 1);
    // Start on one edge, wander to the opposite edge; the cross
    // coordinate random-walks with a pull back toward its lane.
    let lane = 0.12 + 0.76 * random01(&mut state);
    let mut cross = lane;
    let mut drift = 0.0f64;
    for step in 0..=steps {
        let along = step as f64 / steps as f64;
        drift += (random01(&mut state) - 0.5) * 0.16;
        drift *= 0.82;
        cross = (cross + drift + (lane - cross) * 0.10).clamp(0.05, 0.95);
        let (x, y) = if horizontal {
            (along * width, cross * height)
        } else {
            (cross * width, along * height)
        };
        points.push(Point::new(
            clamp_range(x, 2.0, width - 2.0),
            clamp_range(y, 2.0, height - 2.0),
        ));
    }
    points
}

/// Blood-drop outline as a polygon in a `width`x`height` box with
/// its top-left at the origin: pointed top, round belly. Two
/// cubic Beziers sampled evenly; painters fill it, clip a liquid
/// level inside it, and stroke the rim.
pub fn drop_outline(width: f64, height: f64) -> Vec<Point> {
    let (w, h) = (width.max(1.0), height.max(1.0));
    let tip = Point::new(w * 0.5, 0.0);
    let right = Point::new(w, h * 0.68);
    let bottom = Point::new(w * 0.5, h);
    let left = Point::new(0.0, h * 0.68);
    let cubic = |p0: Point, p1: Point, p2: Point, p3: Point, t: f64| {
        let u = 1.0 - t;
        Point::new(
            u * u * u * p0.x + 3.0 * u * u * t * p1.x + 3.0 * u * t * t * p2.x + t * t * t * p3.x,
            u * u * u * p0.y + 3.0 * u * u * t * p1.y + 3.0 * u * t * t * p2.y + t * t * t * p3.y,
        )
    };
    let segments = [
        (
            tip,
            Point::new(w * 0.56, h * 0.30),
            Point::new(w * 0.98, h * 0.44),
            right,
        ),
        (
            right,
            Point::new(w * 1.0, h * 0.90),
            Point::new(w * 0.78, h),
            bottom,
        ),
        (
            bottom,
            Point::new(w * 0.22, h),
            Point::new(0.0, h * 0.90),
            left,
        ),
        (
            left,
            Point::new(w * 0.02, h * 0.44),
            Point::new(w * 0.44, h * 0.30),
            tip,
        ),
    ];
    let mut points = Vec::with_capacity(segments.len() * 16);
    for (p0, p1, p2, p3) in segments {
        for step in 0..16 {
            points.push(cubic(p0, p1, p2, p3, step as f64 / 16.0));
        }
    }
    points
}

/// Smooth tube centreline through layer anchors (bottom to top),
/// Catmull-Rom sampled, for the 3D vein connecting the slabs.
/// Endpoints are preserved exactly.
pub fn vein_path(anchors: &[Point]) -> Vec<Point> {
    if anchors.len() < 2 {
        return anchors.to_vec();
    }
    let mut points = Vec::new();
    for pair in anchors.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        // Control points bow sideways like the upstream stream.
        let bow = (b.y - a.y).abs() * 0.22;
        let c1 = Point::new(a.x + bow, a.y + (b.y - a.y) * 0.35);
        let c2 = Point::new(b.x - bow, a.y + (b.y - a.y) * 0.65);
        for step in 0..20 {
            let t = step as f64 / 20.0;
            let u = 1.0 - t;
            points.push(Point::new(
                u * u * u * a.x + 3.0 * u * u * t * c1.x + 3.0 * u * t * t * c2.x + t * t * t * b.x,
                u * u * u * a.y + 3.0 * u * u * t * c1.y + 3.0 * u * t * t * c2.y + t * t * t * b.y,
            ));
        }
    }
    points.push(*anchors.last().unwrap());
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marble_is_deterministic_bounded_and_veined() {
        let seed = seed_of("/fixture/Projects/Orchard/node_modules");
        let mut crest = 0.0f32;
        let mut pool = 1.0f32;
        for y in 0..40 {
            for x in 0..40 {
                let vein = marble_vein(seed, x as f32 * 7.0, y as f32 * 7.0, 90.0);
                assert!((0.0..=1.0).contains(&vein), "{vein}");
                crest = crest.max(vein);
                pool = pool.min(vein);
                assert_eq!(
                    vein,
                    marble_vein(seed, x as f32 * 7.0, y as f32 * 7.0, 90.0)
                );
            }
        }
        // Both bright crests and dark pools exist: not flat.
        // The exact web is sparse: crests are narrow ridges,
        // so a coarse grid samples their shoulders.
        assert!(crest > 0.3, "crest {crest}");
        assert!(pool < 0.1, "pool {pool}");
        // A different tile seeds a different web.
        let other = seed_of("/fixture/Movies/Field.mov");
        assert_ne!(
            marble_vein(seed, 40.0, 40.0, 90.0),
            marble_vein(other, 40.0, 40.0, 90.0)
        );
        let line = vein_polyline(seed, 300.0, 200.0, 0);
        assert!(line.len() > 8);
        assert!(
            line.iter()
                .all(|p| p.x >= 2.0 && p.x <= 298.0 && p.y >= 2.0 && p.y <= 198.0)
        );
        assert!(vein_polyline(seed, 4.0, 4.0, 0).is_empty());
    }

    #[test]
    fn drop_outline_and_vein_path_geometry() {
        let drop = drop_outline(88.0, 100.0);
        assert!(drop.len() >= 48);
        assert!(drop.iter().all(|p| p.x >= -0.01 && p.x <= 88.01));
        assert!(drop.iter().all(|p| p.y >= -0.01 && p.y <= 100.01));
        // Tip at the top centre, belly reaching the bottom.
        assert!(drop[0].y.abs() < 0.01 && (drop[0].x - 44.0).abs() < 0.01);
        assert!(drop.iter().map(|p| p.y).fold(0.0, f64::max) > 99.0);
        assert!(point_in_polygon(&drop, 44.0, 80.0));
        assert!(!point_in_polygon(&drop, 2.0, 5.0));
        let anchors = [
            Point::new(100.0, 700.0),
            Point::new(160.0, 450.0),
            Point::new(220.0, 200.0),
        ];
        let path = vein_path(&anchors);
        assert_eq!(path.first(), Some(&anchors[0]));
        assert_eq!(path.last(), Some(&anchors[2]));
        assert!(path.len() > 30);
        assert_eq!(vein_path(&anchors[..1]), anchors[..1].to_vec());
    }

    #[test]
    fn mode_arg_parsing() {
        assert_eq!(MaterialMode::parse_mode_arg(""), Some(MaterialMode::Flat));
        assert_eq!(
            MaterialMode::parse_mode_arg("flat"),
            Some(MaterialMode::Flat)
        );
        assert_eq!(
            MaterialMode::parse_mode_arg("liquid"),
            Some(MaterialMode::Liquid)
        );
        assert_eq!(
            MaterialMode::parse_mode_arg("flow"),
            Some(MaterialMode::Liquid)
        );
        assert_eq!(
            MaterialMode::parse_mode_arg("intro"),
            Some(MaterialMode::Liquid)
        );
        assert_eq!(
            MaterialMode::parse_mode_arg("3d"),
            Some(MaterialMode::ThreeD)
        );
        assert_eq!(MaterialMode::parse_mode_arg("bogus"), None);
        // Exact case only, as upstream: capitals are unknown.
        assert_eq!(MaterialMode::parse_mode_arg("FLOW"), None);
        assert_eq!(MaterialMode::parse_mode_arg("Liquid"), None);
        assert_eq!(MaterialMode::parse_mode_arg("3D"), None);
    }

    #[test]
    fn hex_round_trips_through_linear() {
        for hex in [0x392e35, 0x45223b, 0xb91c1c, 0xffffff, 0x000000] {
            let bgra = Rgba::from_hex(hex).to_bgra();
            let back = (u32::from(bgra[2]) << 16) | (u32::from(bgra[1]) << 8) | u32::from(bgra[0]);
            for shift in [16, 8, 0] {
                let want = ((hex >> shift) & 0xff) as i32;
                let got = ((back >> shift) & 0xff) as i32;
                assert!((want - got).abs() <= 1, "{hex:#x} -> {back:#x}");
            }
            assert_eq!(bgra[3], 255);
        }
    }

    #[test]
    fn dry_tints_follow_extensions() {
        assert_eq!(dry_tint("movie.MP4"), 0x45223b);
        assert_eq!(dry_tint("photo.jpg"), 0x583039);
        assert_eq!(dry_tint("song.flac"), 0x403353);
        assert_eq!(dry_tint("backup.tar.gz"), 0x5e4432);
        assert_eq!(dry_tint("notes.md"), 0x514042);
        assert_eq!(dry_tint("binary"), GLASS_TINT);
        assert_eq!(dry_tint(".hidden"), GLASS_TINT);
        assert_eq!(dry_tint("trailing."), GLASS_TINT);
    }

    #[test]
    fn glass_gradient_darkens_downwards() {
        let stops = glass_stops(GLASS_TINT);
        let top = sample_gradient(&stops, 0.0);
        let mid = sample_gradient(&stops, 0.55);
        let bottom = sample_gradient(&stops, 1.0);
        assert!(top.r > mid.r && mid.r > bottom.r);
        assert_eq!(sample_gradient(&stops, -1.0), top);
        assert_eq!(sample_gradient(&stops, 2.0), bottom);
        assert_eq!(sample_gradient(&[], 0.5).a, 0.0);
    }

    #[test]
    fn vessel_level_air_and_lip_clamps() {
        assert_eq!(air_gap(29.0), 0.0);
        assert_eq!(air_gap(100.0), 10.0);
        assert_eq!(air_gap(1000.0), 24.0);
        assert_eq!(lip_offset(0.0), 2.2);
        assert_eq!(lip_offset(10_000.0), 7.0);
        assert!((lip_offset(100.0) - 4.0).abs() < 1e-9);

        let half = Vessel::new(200.0, 100.0, 50, 100);
        assert_eq!(half.level, 0.5);
        assert_eq!(half.surface_y, 50.0);
        assert_eq!(half.depth, 50.0);
        assert!(!half.brim);
        // Full tall vessel keeps its air gap; full short is brim.
        let full = Vessel::new(200.0, 100.0, 100, 100);
        assert_eq!(full.surface_y, 10.0);
        let brim = Vessel::new(200.0, 20.0, 100, 100);
        assert!(brim.brim);
        // Brim pushes the surface off-tile and kills the lip.
        assert_eq!(brim.surface_y, -40.0);
        assert_eq!(brim.lip, 0.0);
        assert_eq!(
            brim.surface_at(50.0, 200.0, 20.0, [0.0; 3], 0.0, 0.0, 0.0, 0.5),
            (-40.0, -40.0)
        );
        assert_eq!(Vessel::new(200.0, 100.0, 0, 0).level, 0.0);
        assert_eq!(level_of(150, 100), 1.0);
    }

    #[test]
    fn held_and_lip_follow_the_shader() {
        // held: most * tanh(s / most), room by direction.
        assert!((held(10.0, 5.0, 100.0) - 100.0 * (0.1f64).tanh()).abs() < 1e-12);
        assert!((held(-10.0, 5.0, 100.0) + 5.0 * (2.0f64).tanh()).abs() < 1e-12);
        assert_eq!(held(0.0, 5.0, 100.0), 0.0);
        // Room floor of 0.01 keeps it finite and bounded.
        assert!(held(50.0, 0.0, 0.0).abs() <= 0.01);
        // Lip: width term clamped to min(up, below).
        // w=100 -> 4.0; h=100 level 0.5: top 50, up 42.5,
        // below 30, so the width term stands.
        assert_eq!(Vessel::with_level(100.0, 100.0, 0.5).lip, 4.0);
        // Nearly empty: top 99, below = 0.6, lip clamps to it
        // even though the width term wants 7.
        let low = Vessel::with_level(1000.0, 100.0, 0.01);
        assert!((low.lip - 0.6).abs() < 1e-9, "{}", low.lip);
        // Nearly full tall vessel: top = air = 10, up = 8.5.
        let full = Vessel::with_level(1000.0, 100.0, 0.99);
        assert_eq!(full.surface_y, 10.0);
        assert_eq!(full.lip, 7.0);
        // Settled surface: front on the level line, back one
        // lip above it.
        let vessel = Vessel::with_level(200.0, 100.0, 0.5);
        let (front, back) = vessel.surface_at(80.0, 200.0, 100.0, [0.0; 3], 0.0, 3.0, 0.0, 0.5);
        assert_eq!(front, 50.0);
        assert!((back - (50.0 - vessel.lip)).abs() < 1e-9);
        // Stirred surface stays within the held room.
        for step in 0..=40 {
            let x = step as f64 * 5.0;
            let (front, back) =
                vessel.surface_at(x, 200.0, 100.0, [2.0, 1.0, 0.5], 1.0, 3.0, 0.25, 0.5);
            assert!(front > 50.0 - 42.5 && front < 50.0 + 30.0, "{front}");
            assert!(back <= front - 0.4 * vessel.lip + 1e-9, "{back} {front}");
        }
        // Radius rule by group/outer/wet/dry.
        assert_eq!(vessel_radius_for(500.0, 500.0, 0.0, true, true), 11.0);
        assert_eq!(vessel_radius_for(500.0, 500.0, 0.0, true, false), 7.0);
        assert_eq!(vessel_radius_for(500.0, 500.0, 0.5, false, false), 7.0);
        assert_eq!(vessel_radius_for(500.0, 500.0, 0.0, false, false), 14.0);
        assert_eq!(vessel_radius_for(20.0, 20.0, 0.5, false, false), 4.8);
        // Slab thickness: lift at depth 0, capped deeper.
        assert_eq!(slab_thickness(0, 13.0, 10.0), 13.0);
        assert_eq!(slab_thickness(1, 13.0, 10.0), 3.0);
        assert_eq!(slab_thickness(2, 13.0, 100.0), 13.0);
    }

    #[test]
    fn wave_is_bounded_by_amplitudes() {
        for step in 0..=100 {
            let x = step as f64 * 2.0;
            assert!(stir_wave_y(x, 200.0, 1.0).abs() <= 4.0 + 1e-9);
            assert!(stir_wave_y(x, 200.0, 0.5).abs() <= 2.0 + 1e-9);
        }
        assert_eq!(stir_wave_y(10.0, 200.0, 0.0), 0.0);
        assert_eq!(wave_y(10.0, 0.0, WAVE_AMPLITUDES), 0.0);
        // At the left wall every mode peaks together.
        assert!((wave_y(0.0, 200.0, WAVE_AMPLITUDES) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn liquid_darkens_with_depth() {
        let reach = liquid_reach(200.0);
        assert_eq!(reach, 180.0);
        assert_eq!(liquid_reach(10.0), 40.0);
        assert_eq!(liquid_reach(10_000.0), 420.0);
        let skin = liquid_color(0.0, reach);
        let middle = liquid_color(reach * 0.5, reach);
        let floor = liquid_color(reach, reach);
        assert!(skin.r > middle.r && middle.r > floor.r);
        assert!((floor.r - LIQUID_DEEP.r).abs() < 0.01);
        assert!(skin_glow(0.0).r > skin_glow(20.0).r);
        assert!(air_glow(0.0, 100.0).r > air_glow(50.0, 100.0).r);
        assert!(wall_factor(0.0, 100.0) < wall_factor(50.0, 100.0));
        assert_eq!(vein_falloff(0.0, 0.016), 1.0);
        assert!(vein_falloff(100.0, 0.016) < 0.25);
    }

    #[test]
    fn halo_strength_scales_and_clamps() {
        let full = halo_strength(1.0, 1.0, 1.0, 200.0, 200.0);
        assert!((full - 0.48).abs() < 1e-9);
        assert!(halo_strength(1.0, 1.0, 0.0, 200.0, 200.0) < full);
        assert!(halo_strength(1.0, 1.0, 1.0, 20.0, 20.0) < full);
        assert_eq!(halo_strength(0.0, 1.0, 1.0, 200.0, 200.0), 0.0);
        assert_eq!(halo_strength(2.0, 2.0, 2.0, 200.0, 200.0), full);
    }

    #[test]
    fn projection_at_zero_spread_and_turn_is_identity() {
        let map = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let flat = layer_projection(map, 0, 3, 0.0, DEFAULT_TURN);
        assert_eq!(flat.at, map);
        assert_eq!(flat.skew, 0.0);
        assert_eq!(flat.slope, 0.0);
        assert_eq!(flat.lift, 0.0);
        let p = flat.project(map, 300.0, 200.0);
        assert!((p.x - 300.0).abs() < 1e-9 && (p.y - 200.0).abs() < 1e-9);
        // Turn 0 at full spread: no shear, only the layer slot.
        let straight = layer_projection(map, 1, 3, 1.0, 0.0);
        assert_eq!(straight.skew, 0.0);
        assert_eq!(straight.slope, 0.0);
        assert!(straight.lift > 0.0);
        // Project/unproject round-trips under shear.
        let turned = layer_projection(map, 2, 3, 1.0, DEFAULT_TURN);
        let screen = turned.project(map, 700.0, 450.0);
        let back = turned.unproject(map, screen.x, screen.y);
        assert!((back.x - 700.0).abs() < 1e-6, "{back:?}");
        assert!((back.y - 450.0).abs() < 1e-6, "{back:?}");
        assert_eq!(clamp_turn(2.0), 0.5);
        assert_eq!(clamp_turn(-2.0), -0.5);
    }

    #[test]
    fn clamp_range_never_panics_on_inverted_or_nan_bounds() {
        // Exact v0.3.0 startup crash: liquid surface on a tile
        // with inner height 1.91pt inverted the clamp bounds.
        let y = clamp_range(741.18, 741.2263165987882, 741.1365945346329);
        assert_eq!(y, 741.2263165987882);
        assert_eq!(clamp_range(5.0, 0.0, 10.0), 5.0);
        assert_eq!(clamp_range(-5.0, 0.0, 10.0), 0.0);
        assert_eq!(clamp_range(15.0, 0.0, 10.0), 10.0);
        assert_eq!(clamp_range(f64::NAN, 2.0, 10.0), 2.0);
        assert_eq!(clamp_range(5.0, f64::NAN, 10.0), 5.0);
        assert_eq!(clamp_range(50.0, f64::NAN, 10.0), 10.0);
        assert_eq!(clamp_range(5.0, 2.0, f64::NAN), 5.0);
        assert_eq!(clamp_range(f64::NAN, f64::NAN, f64::NAN), 0.0);
        // Sweep tile inner sizes incl. sub-2pt: surface clamp
        // bounds rect.y+1 ..= rect.y+h-1 must never panic.
        for h in [0.0, 0.5, 1.0, 1.91, 2.0, 3.91, 10.0, 900.0] {
            let rect_y = 740.2263165987882;
            let y = clamp_range(rect_y + h * 0.5, rect_y + 1.0, rect_y + h - 1.0);
            assert!(y.is_finite(), "h={h}");
        }
    }

    #[test]
    fn extruded_faces_are_non_degenerate_and_shaded() {
        let faces = extruded_faces(Rect::new(10.0, 20.0, 100.0, 60.0), 12.0, DEFAULT_TURN);
        let area = |poly: [Point; 4]| {
            let mut sum = 0.0;
            for i in 0..4 {
                let (a, b) = (poly[i], poly[(i + 1) % 4]);
                sum += a.x * b.y - b.x * a.y;
            }
            (sum / 2.0).abs()
        };
        assert!((area(faces.roof) - 6000.0).abs() < 1e-9);
        assert!(area(faces.side_a) > 0.0);
        assert!(area(faces.side_b) > 0.0);
        assert!(face_shade(FaceKind::Roof) > face_shade(FaceKind::SideA));
        assert!(face_shade(FaceKind::SideA) > face_shade(FaceKind::SideB));
        // Roof is lifted above the base rect.
        assert!(faces.roof[0].y < 20.0);
    }

    #[test]
    fn hit_testing_inside_outside_and_order() {
        let back = extruded_faces(Rect::new(0.0, 0.0, 100.0, 100.0), 10.0, 0.37);
        let front = extruded_faces(Rect::new(50.0, 50.0, 100.0, 100.0), 10.0, 0.37);
        // Inside the front roof (shifted up by the depth).
        assert_eq!(
            hit_test_boxes(&[back, front], 100.0, 90.0),
            Some((1, FaceKind::Roof))
        );
        // Only inside the back roof.
        assert_eq!(
            hit_test_boxes(&[back, front], 20.0, 20.0),
            Some((0, FaceKind::Roof))
        );
        // Outside everything.
        assert_eq!(hit_test_boxes(&[back, front], 500.0, 500.0), None);
        // The exposed bottom side catches points below the roof.
        let side = back.hit(50.0, 97.0);
        assert_eq!(side, Some(FaceKind::SideA));
        assert!(point_in_polygon(&back.roof, back.roof[0].x, back.roof[0].y));
        assert!(!point_in_polygon(&back.roof, -10.0, -10.0));
    }
}
