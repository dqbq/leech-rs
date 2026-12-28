//! Headless `--render` frames and `--shot` proof images: pure
//! CPU rasterizers ported in shape from upstream `shots.blood`
//! and `look.blood`/`liquid.blood`.
//!
//! Upstream renders a scripted visit at 1440x900 logical points
//! with a 2x pixel size, writing BGRA frames to stdout on a
//! 60 fps clock: `leech ROOT --render FROM TO [SPEED [EVERY
//! [flow|intro]]]`. The scan runs first and is played back with
//! the arrival times of its batches. In this port the scripted
//! visit itself lives in `super::visit`; this module is the
//! treemap/material painter plus the full-window shot.
//!
//! MODE words (exact case, as upstream; capitals are unknown):
//! - no MODE, `flow`, `intro`, and any unknown word: the
//!   scripted visit (routed by the CLI, not this module);
//! - `flat`: the treemap alone, flat palette, no text/chrome;
//! - `liquid`: the nested frame layout with the vessel
//!   material from [`super::material`];
//! - `3d`/`three-d`/`threed`: the detail layout as projected
//!   slabs. Liquid/3D are CPU ports of the shader math, not
//!   pixel-identical to the GPU material (no dithering or
//!   tonemapping). The flat default is byte-pinned by test.
//!
//! Scan playback in the material painter is approximated, not
//! replayed batch by batch: each frame's growth progress is
//! `frame_time * SPEED / scan_seconds` (see
//! [`playback_progress`]) and tiles grow into their final
//! rects in size order. A fast scan therefore reaches the
//! finished map within a frame or two unless `SPEED` is small,
//! where upstream would show batches arriving.
//!
//! Exit codes of the CLI render path (upstream `shots.blood`,
//! for the record; this module only paints): 0 after the
//! stderr summary, 2 for a missing FROM/TO, 3 when the
//! headless window does not open, 4 for no render target or a
//! short pixel read, 5 when writing a frame fails (broken
//! pipe included), 6 when a required shader does not compile.
//! The CPU port has no window or shader, so it produces only
//! 0, 2 and 5. A non-finite TO is rejected before the frame
//! loop ([`render_frame_count`]): upstream would cast it to
//! an effectively endless frame count.
//!
//! The stderr summary, `N cells, slowest frame on the CPU
//! X µs, scan ended at Y s`, means: N is the cell count of
//! the final layout (the visit's last cell list; the material
//! painter's finished-map count, also reported when no frame
//! falls in FROM..TO); X is the slowest advance+draw —
//! upstream and the visit time every stepped frame, written
//! or not, while the stateless material painter times only
//! written frames; Y is when the played-back scan finished,
//! capped at the last stepped frame.
//!
//! Rendering is deterministic: the same [`Disk`] at the same
//! size and progress always produces the same bytes. Entries
//! sort by size with name/path tie-breaks and no hash-map
//! iteration order reaches the pixels. Shot painters take a
//! clock (seconds on the 8-second flow clock); the shot
//! passes [`FROZEN_CLOCK`] so stills are reproducible.

use std::cmp::Reverse;
use std::path::PathBuf;

use super::classify::Kind;
use super::filter::{AGE_LABELS, Filter, SIZE_LABELS};
use super::format::{age_text, count_text, size_text};
use super::frames::{FrameCell, FrameOptions, layout_frames};
use super::inspect::item_title;
use super::material::{
    BG_HEX, BONE_HEX, DEFAULT_TURN, FRESH_HEX, FaceKind, GLASS_TINT, MaterialMode, PILL_ON_HEX,
    Point, Rgba, SEARCH_BORDER_HEX, SOLID_HEX, TUBE_BORDER_HEX, TUBE_KEEP_HEX, TUBE_RED_HEX,
    Vessel, air_gap, air_glow, clamp_range, detail_fade, dry_tint, face_shade, fine_factor,
    glass_stops, gradient_noise, hash1, layer_projection, layer_projection_anchored, layer_target,
    liquid_color, liquid_reach, marble_pool, marble_vein, marble_web, point_in_polygon,
    sample_gradient, seed_of, skin_color, skin_glow_fine, slab_faces, slab_thickness, smoothstep,
    turned, vein_path, vessel_radius_for, wall_factor,
};
use super::scan::{Disk, Node};
use super::treemap::{Rect, squarify};
use crate::fonts::Face;

/// Upstream logical window size, in points (`shots.blood` W/H).
pub const LOGICAL_WIDTH: f64 = 1440.0;
pub const LOGICAL_HEIGHT: f64 = 900.0;
/// Upstream pixel size for the 1440x900 window: frames are 2880x1800.
pub const PIXEL_SCALE: u32 = 2;

/// Cell inclusion, as in the GPUI view (upstream `MIN_AREA`): at most
/// 160 cells, each covering at least 70 square logical points; the
/// remainder folds into one "small files" cell.
const MAX_CELLS: usize = 160;
const MIN_CELL_AREA_PT: f64 = 70.0;

/// How much of the growth animation is tile stagger: the largest tile
/// starts at progress 0, the smallest at `STAGGER`, and every tile is
/// at full size at progress 1.
const STAGGER: f64 = 0.35;

/// Window background of the GPUI view (`rgb(0x0f172a)`), as BGRA.
const BACKGROUND: [u8; 4] = bgra(0x0f172a);
/// "small files" remainder cell (`rgb(0x1e293b)` in the view).
const REST_COLOR: [u8; 4] = bgra(0x1e293b);

/// `0xRRGGBB` to a BGRA pixel with opaque alpha.
const fn bgra(hex: u32) -> [u8; 4] {
    [
        (hex & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        ((hex >> 16) & 0xff) as u8,
        255,
    ]
}

/// Multiply an `0xRRGGBB` colour's channels by `factor`, clamped.
fn shade(hex: u32, factor: f64) -> [u8; 4] {
    let channel = |shift: u32| {
        let value = ((hex >> shift) & 0xff) as f64 * factor;
        value.round().clamp(0.0, 255.0) as u8
    };
    [channel(0), channel(8), channel(16), 255]
}

/// Frame dimensions in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSpec {
    pub width: u32,
    pub height: u32,
}

impl FrameSpec {
    /// The upstream `--render` frame: 1440x900 logical at 2x.
    pub const UPSTREAM: Self = Self {
        width: LOGICAL_WIDTH as u32 * PIXEL_SCALE,
        height: LOGICAL_HEIGHT as u32 * PIXEL_SCALE,
    };

    #[cfg(test)]
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Bytes per BGRA frame: `width * height * 4`, or `None`
    /// when that overflows `usize` (a spec no allocation can
    /// satisfy).
    pub fn checked_byte_len(&self) -> Option<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)
    }

    /// Bytes per BGRA frame, saturating at `usize::MAX` for a
    /// spec [`FrameSpec::checked_byte_len`] rejects. Painters
    /// check first and paint nothing for such a spec.
    pub fn byte_len(&self) -> usize {
        self.checked_byte_len().unwrap_or(usize::MAX)
    }
}

/// One rasterized frame and the number of treemap cells it was laid
/// out from (the upstream summary's "N cells").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// BGRA pixels, row-major, `spec.byte_len()` bytes.
    pub pixels: Vec<u8>,
    pub cells: usize,
}

/// The finished map at `width`x`height`, as BGRA bytes.
#[cfg(test)]
pub fn render_frame(disk: &Disk, width: u32, height: u32) -> Vec<u8> {
    render_at(disk, FrameSpec::new(width, height), 1.0).pixels
}

/// The map at growth `progress` in `0.0..=1.0` (clamped; NaN counts
/// as 0). At 1.0 this is exactly [`render_frame`]; at 0.0 it is the
/// bare background. Tiles grow around their centres in size order,
/// staggered by rank, so intermediate frames are deterministic too.
pub fn render_at(disk: &Disk, spec: FrameSpec, progress: f64) -> Frame {
    if spec.width == 0 || spec.height == 0 || spec.checked_byte_len().is_none() {
        return Frame {
            pixels: Vec::new(),
            cells: 0,
        };
    }
    let cells = layout_cells(disk, spec);
    let mut pixels = BACKGROUND
        .as_slice()
        .repeat(spec.width as usize * spec.height as usize);
    let progress = if progress.is_nan() {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    };
    // The view insets each tile by 1 logical point, leaving a 2-point
    // gap of background between neighbours; scale that to pixels.
    let inset = (spec.width as f64 / LOGICAL_WIDTH).round().max(1.0);
    let count = cells.len();
    for (rank, cell) in cells.iter().enumerate() {
        let delay = if count > 1 {
            STAGGER * rank as f64 / (count - 1) as f64
        } else {
            0.0
        };
        let t = ((progress - delay) / (1.0 - STAGGER)).clamp(0.0, 1.0);
        if t <= 0.0 {
            continue;
        }
        // Smoothstep easing; scale lengths by its square root so the
        // tile's area grows with the eased progress.
        let eased = t * t * (3.0 - 2.0 * t);
        let scale = eased.sqrt();
        let rect = cell.rect;
        let grown = Rect::new(
            rect.x + rect.w * (1.0 - scale) / 2.0,
            rect.y + rect.h * (1.0 - scale) / 2.0,
            rect.w * scale,
            rect.h * scale,
        );
        fill_rect(&mut pixels, spec, grown, inset, cell.color);
    }
    Frame {
        pixels,
        cells: count,
    }
}

/// How many cells the finished map at `spec` is laid out from, without
/// rasterizing. The summary line needs this even when no frame falls
/// inside the requested FROM..TO range.
pub fn cell_count(disk: &Disk, spec: FrameSpec) -> usize {
    layout_cells(disk, spec).len()
}

/// Parse the `--render` MODE argument into a material.
/// Matching is exact-case (see [`MaterialMode::parse_mode_arg`]):
/// unknown words, capitals included, fall back to flat here;
/// the CLI routes unknown words to the scripted visit before
/// ever calling this, as upstream does.
pub fn parse_render_mode(arg: &str) -> MaterialMode {
    MaterialMode::parse_mode_arg(arg).unwrap_or_default()
}

/// The map at growth `progress` in the given material. Flat is
/// exactly [`render_at`]; liquid and 3D paint the nested frame
/// layout (detail layout for 3D) with the same staggered growth,
/// so the final frame is the finished material map.
pub fn render_at_mode(disk: &Disk, spec: FrameSpec, progress: f64, mode: MaterialMode) -> Frame {
    if mode == MaterialMode::Flat {
        return render_at(disk, spec, progress);
    }
    if spec.width == 0 || spec.height == 0 || spec.checked_byte_len().is_none() {
        return Frame {
            pixels: Vec::new(),
            cells: 0,
        };
    }
    // Liquid/3D sit on the upstream near-black; the flat frame
    // keeps its pinned background byte-for-byte.
    let mut pixels = bgra(BG_HEX)
        .as_slice()
        .repeat(spec.width as usize * spec.height as usize);
    let progress = if progress.is_nan() {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    };
    let cells = layout_frame_cells(disk, spec, mode == MaterialMode::ThreeD);
    let count = cells.len();
    // Points per pixel inverse: layout is in logical points, the
    // frame is LOGICAL_WIDTH points wide however wide it is.
    let scale = spec.width as f64 / LOGICAL_WIDTH;
    for (rank, cell) in cells.iter().enumerate() {
        let Some(grown) = grown_rect(cell.rect, rank, count, progress) else {
            continue;
        };
        match mode {
            MaterialMode::Liquid => paint_liquid(&mut pixels, spec, scale, cell, grown),
            MaterialMode::ThreeD => paint_3d(&mut pixels, spec, scale, cell, grown),
            MaterialMode::Flat => unreachable!("flat returns above"),
        }
    }
    Frame {
        pixels,
        cells: count,
    }
}

/// How many cells the finished map in `mode` is laid out from,
/// without rasterizing. See [`cell_count`].
pub fn cell_count_mode(disk: &Disk, spec: FrameSpec, mode: MaterialMode) -> usize {
    match mode {
        MaterialMode::Flat => cell_count(disk, spec),
        MaterialMode::Liquid => layout_frame_cells(disk, spec, false).len(),
        MaterialMode::ThreeD => layout_frame_cells(disk, spec, true).len(),
    }
}

/// Nested frame layout over the logical frame area.
fn layout_frame_cells(disk: &Disk, spec: FrameSpec, detail: bool) -> Vec<FrameCell> {
    if spec.width == 0 || spec.height == 0 {
        return Vec::new();
    }
    let logical_height = spec.height as f64 * LOGICAL_WIDTH / spec.width as f64;
    let area = Rect::new(0.0, 0.0, LOGICAL_WIDTH, logical_height);
    let options = if detail {
        FrameOptions::detail()
    } else {
        FrameOptions::default()
    };
    layout_frames(&disk.root, area, options)
}

/// A cell rect at growth `progress`, staggered by rank like the
/// flat renderer; `None` before the tile starts growing.
fn grown_rect(rect: Rect, rank: usize, count: usize, progress: f64) -> Option<Rect> {
    let delay = if count > 1 {
        STAGGER * rank as f64 / (count - 1) as f64
    } else {
        0.0
    };
    let t = ((progress - delay) / (1.0 - STAGGER)).clamp(0.0, 1.0);
    if t <= 0.0 {
        return None;
    }
    let eased = t * t * (3.0 - 2.0 * t);
    let scale = eased.sqrt();
    Some(Rect::new(
        rect.x + rect.w * (1.0 - scale) / 2.0,
        rect.y + rect.h * (1.0 - scale) / 2.0,
        rect.w * scale,
        rect.h * scale,
    ))
}

/// Growth progress for `frame` on the 60 fps clock, approximating the
/// upstream scan playback: the scan took `scan_seconds` and plays
/// `speed` times faster than real time. A zero-length scan is done
/// immediately; a non-positive or NaN speed never gets anywhere
/// (upstream merges no batches either).
pub fn playback_progress(frame: u64, speed: f64, scan_seconds: f64) -> f64 {
    if scan_seconds <= 0.0 || scan_seconds.is_nan() {
        return 1.0;
    }
    if speed <= 0.0 || speed.is_nan() {
        return 0.0;
    }
    // Infinite speed finishes at once, an infinite scan never
    // does; inf/inf is NaN and counts as no progress.
    let progress = ((frame as f64 / 60.0) * speed / scan_seconds).clamp(0.0, 1.0);
    if progress.is_nan() { 0.0 } else { progress }
}

/// Frames to step for a `--render FROM TO` window ending at
/// `to` seconds on the 60 fps clock: `floor(to * 60)`, or
/// `None` when `to` is non-finite or negative. Rejecting an
/// infinite TO here keeps the CLI from casting it to an
/// effectively endless frame count (upstream casts blindly).
pub fn render_frame_count(to: f64) -> Option<u64> {
    if !to.is_finite() || to < 0.0 {
        return None;
    }
    Some((to * 60.0) as u64)
}

struct Entry {
    name: String,
    path: PathBuf,
    bytes: u64,
    color: [u8; 4],
}

struct Cell {
    rect: Rect,
    color: [u8; 4],
}

/// Root children plus loose root files, laid out as treemap cells.
/// This mirrors the GPUI view's `build_tiles` at the root: zero-byte
/// entries skipped, size order, at most [`MAX_CELLS`] cells of at
/// least [`MIN_CELL_AREA_PT`] square points, remainder as one cell.
/// The view measures that minimum against its map area; here the map
/// is the whole frame, so the logical frame area is used instead.
fn layout_cells(disk: &Disk, spec: FrameSpec) -> Vec<Cell> {
    if spec.width == 0 || spec.height == 0 {
        return Vec::new();
    }
    let root = &disk.root;
    let mut entries: Vec<Entry> = Vec::new();
    for child in &root.children {
        if child.bytes == 0 {
            continue;
        }
        entries.push(Entry {
            name: child.name.clone(),
            path: child.path.clone(),
            bytes: child.bytes,
            color: folder_color(child.category, &child.name),
        });
    }
    for file in &root.loose {
        if file.bytes == 0 {
            continue;
        }
        entries.push(Entry {
            name: file.name.clone(),
            path: file.path.clone(),
            bytes: file.bytes,
            color: file_color(&file.name),
        });
    }
    // Size order, with name/path tie-breaks so equal sizes cannot
    // swap between runs (the view's stable sort keeps scan order).
    entries.sort_by(|a, b| {
        Reverse(a.bytes)
            .cmp(&Reverse(b.bytes))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });

    // Denominator is the root's own total, as in upstream
    // `parts`, not the sum of listed entries: bytes no entry
    // lists still count toward the minimum and the remainder.
    let total = root.bytes;
    if total == 0 {
        return Vec::new();
    }
    // Logical area: the frame is LOGICAL_WIDTH points wide, however
    // many pixels that is, so the minimum cell keeps its point size.
    let logical_area = LOGICAL_WIDTH * (spec.height as f64 * LOGICAL_WIDTH / spec.width as f64);
    let min_bytes = ((total as f64 * MIN_CELL_AREA_PT / logical_area) as u64).saturating_add(1);
    let mut kept: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| entry.bytes >= min_bytes)
        .collect();
    let mut kept_bytes: u64 = kept
        .iter()
        .fold(0u64, |sum, entry| sum.saturating_add(entry.bytes));
    if kept.len() > MAX_CELLS {
        for entry in kept.drain(MAX_CELLS..) {
            kept_bytes = kept_bytes.saturating_sub(entry.bytes);
        }
    }
    // REST is the remainder, and it re-sorts into size order
    // with the kept cells (upstream pushes then sorts again):
    // a large remainder belongs at the front, not the tail.
    let rest_bytes = total.saturating_sub(kept_bytes);
    if rest_bytes >= min_bytes && !kept.is_empty() {
        kept.push(Entry {
            name: "small files".to_string(),
            path: PathBuf::new(),
            bytes: rest_bytes,
            color: REST_COLOR,
        });
        kept.sort_by(|a, b| {
            Reverse(a.bytes)
                .cmp(&Reverse(b.bytes))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.path.cmp(&b.path))
        });
    }

    let sizes: Vec<f64> = kept.iter().map(|entry| entry.bytes as f64).collect();
    let area = Rect::new(0.0, 0.0, spec.width as f64, spec.height as f64);
    squarify(&sizes, area)
        .into_iter()
        .zip(kept)
        .map(|(rect, entry)| Cell {
            rect,
            color: entry.color,
        })
        .collect()
}

/// Bloat folders are the view's red (`0xb91c1c`), shaded by kind so
/// categories read apart; neutral folders are its glass (`0x334155`),
/// shaded by a deterministic name hash. The view paints both flat.
fn folder_color(category: Option<Kind>, name: &str) -> [u8; 4] {
    match category {
        Some(kind) => shade(0xb91c1c, 0.78 + 0.03 * kind.index() as f64),
        None => shade(0x334155, 0.90 + 0.20 * hash01(name)),
    }
}

/// File-extension glass colours, exactly the view's palette.
fn file_color(name: &str) -> [u8; 4] {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let hex = match ext.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" => 0x7e3a5e, // plum
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "svg" | "bmp" => 0xa84a5e, // rose
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => 0x6d4a8a, // violet
        "zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar" | "dmg" | "iso" => 0xa87a2e, // amber
        "pdf" | "doc" | "docx" | "txt" | "md" | "xls" | "xlsx" | "ppt" | "pptx" => 0x8a7a63, // taupe
        _ => 0x475569,
    };
    bgra(hex)
}

/// FNV-1a over the name, folded to `0.0..=1.0`. Stable across runs
/// and platforms, unlike `DefaultHasher`.
fn hash01(name: &str) -> f64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % 1000) as f64 / 999.0
}

/// Stir of the rendered surface: a settled frame still shows a
/// gentle wave, as the shader's resting swell does.
const RENDER_STIR: f64 = 0.5;

/// Frozen flow clock for stills, in seconds on the 8-second
/// clock. Drop/stream/funnel painters take a clock parameter;
/// the shot passes this so its phases are reproducible.
pub const FROZEN_CLOCK: f32 = 0.40;

/// Paint one liquid/glass cell: glass gradient for dry tiles, and
/// for a vessel a wavy surface with a bright skin strip on its
/// far edge and depth-graded liquid below. Frames paint darker
/// glass with a lighter head band; their children paint over.
fn paint_liquid(pixels: &mut [u8], spec: FrameSpec, scale: f64, cell: &FrameCell, rect: Rect) {
    if !rect.x.is_finite() || !rect.y.is_finite() || !rect.w.is_finite() || !rect.h.is_finite() {
        return;
    }
    let inset = if cell.is_group { 0.0 } else { 0.5 };
    let x0 = ((rect.x + inset) * scale)
        .round()
        .clamp(0.0, spec.width as f64) as u32;
    let y0 = ((rect.y + inset) * scale)
        .round()
        .clamp(0.0, spec.height as f64) as u32;
    let x1 = ((rect.x + rect.w - inset) * scale)
        .round()
        .clamp(0.0, spec.width as f64) as u32;
    let y1 = ((rect.y + rect.h - inset) * scale)
        .round()
        .clamp(0.0, spec.height as f64) as u32;
    if x0 >= spec.width || y0 >= spec.height || x1 <= x0 || y1 <= y0 {
        return;
    }
    let tint = if cell.is_dir || cell.is_rest {
        GLASS_TINT
    } else {
        dry_tint(&cell.name)
    };
    let stops = glass_stops(tint);
    let glass_factor = if cell.is_group { 0.55 } else { 1.0 };
    let seed = seed_of(&cell.path.to_string_lossy());
    // Absolute vein density (upstream `pos * 0.010`), not per-tile:
    // small tiles get one broad ridge, not a dense contour web.
    let marble_scale = 100.0;
    // Groups are frames, not vessels: no liquid of their own.
    let level = if cell.is_group { 0.0 } else { cell.level() };
    let radius = vessel_radius_for(rect.w, rect.h, level, cell.is_group, cell.depth == 0);
    let vessel = Vessel::with_level(rect.w, rect.h, level);
    let wet = level > 0.0015;
    let reach = liquid_reach(rect.h as f32);
    let small = rect.w.min(rect.h) as f32;
    // Per-column surface: exact front/back edges (held swell
    // plus pointer wake at the centre contact), frozen clock.
    let columns: Vec<(f64, f64)> = (x0..x1)
        .map(|x| {
            let local_x = (x as f64 + 0.5) / scale - rect.x;
            vessel.surface_at(
                local_x,
                rect.w,
                rect.h,
                [0.0; 3],
                RENDER_STIR,
                (seed % 32) as f64,
                f64::from(FROZEN_CLOCK) / 8.0,
                0.5,
            )
        })
        .collect();
    let stride = spec.width as usize * 4;
    for y in y0..y1 {
        let local_y = (y as f64 + 0.5) / scale - rect.y;
        let t = if rect.h > 0.0 {
            (local_y / rect.h) as f32
        } else {
            0.0
        };
        let mut glass = sample_gradient(&stops, t).scaled(glass_factor);
        if cell.head && local_y < cell.head_height {
            glass = glass.plus(Rgba::rgb(0.020, 0.016, 0.016));
        }
        let sunk = (local_y - vessel.surface_y) as f32;
        let liquid = liquid_color(sunk, reach).plus(skin_glow_fine(sunk, fine_factor(small)));
        let row = y as usize * stride;
        for (index, x) in (x0..x1).enumerate() {
            let (front, back) = columns[index];
            let local_x = (x as f64 + 0.5) / scale - rect.x;
            // Rounded corners by signed distance: outside the
            // outline the tile does not paint, and the SDF
            // inset (not the axis inset) drives the wall term.
            let d = rrect_sdf(rect.x + local_x, rect.y + local_y, rect, radius);
            if d > 0.0 {
                continue;
            }
            let inset_sdf = (-d).max(0.0) as f32;
            let wall = wall_factor(inset_sdf, small);
            // Liquid marble: vein crests brighten toward bone,
            // pools deepen; dry glass gets the same web fainter.
            let vein = marble_vein(seed, local_x as f32, local_y as f32, marble_scale);
            let pool = marble_pool(seed, local_x as f32, local_y as f32, marble_scale);
            let marble = |base: Rgba, strength: f32| {
                base.scaled(0.78 + 0.34 * pool)
                    .plus(Rgba::rgb(0.30, 0.20, 0.19).scaled(vein * strength))
            };
            let color = if !wet {
                if cell.is_group {
                    glass
                } else {
                    marble(glass, 0.38)
                }
            } else if local_y < back {
                marble(glass, 0.25).plus(air_glow((back - local_y) as f32, small))
            } else if local_y < front {
                let across = ((local_y - back) / (front - back).max(0.5)) as f32;
                skin_color(across)
            } else {
                marble(liquid, 0.55).scaled(wall)
            };
            // Inner glow rim on wet tiles, top light band.
            let inset = inset_sdf;
            let color = if wet && inset < 3.0 {
                color.plus(Rgba::rgb(0.35, 0.03, 0.03).scaled(1.0 - inset / 3.0))
            } else if wet && local_y < 7.0 {
                color.plus(Rgba::rgb(0.10, 0.02, 0.02).scaled(1.0 - local_y as f32 / 7.0))
            } else {
                color
            };
            let at = row + x as usize * 4;
            pixels[at..at + 4].copy_from_slice(&color.to_bgra());
        }
    }
}

/// Paint one 3D cell: its rect projected through the layer's
/// affine transform and extruded into a slab, sides shaded below
/// the roof. Frames are shallow slabs; leaves stand taller.
fn paint_3d(pixels: &mut [u8], spec: FrameSpec, scale: f64, cell: &FrameCell, rect: Rect) {
    let logical_height = spec.height as f64 * LOGICAL_WIDTH / spec.width as f64;
    let map = Rect::new(0.0, 0.0, LOGICAL_WIDTH, logical_height);
    let projection = layer_projection(map, 0, 1, 1.0, DEFAULT_TURN);
    // Roof is the projected rect; thickness is the one slab
    // rule (lift at depth 0, capped deeper), sides are the
    // vertical sweep. No per-painter depth invention.
    let corners = projection.project_rect(map, rect);
    let projected_h = rect.h / logical_height.max(1.0) * projection.at.h;
    let thickness = slab_thickness(cell.depth, projection.lift, projected_h);
    let faces = slab_faces(corners, thickness, projection.skew);
    let base = if !cell.is_group && cell.level() > 0.0015 {
        liquid_color(rect.h as f32 * 0.3, liquid_reach(rect.h as f32))
    } else {
        let tint = if cell.is_dir || cell.is_rest {
            GLASS_TINT
        } else {
            dry_tint(&cell.name)
        };
        let factor = if cell.is_group { 0.55 } else { 1.0 };
        sample_gradient(&glass_stops(tint), 0.4).scaled(factor)
    };
    for (kind, polygon) in faces.paint_order() {
        let color = base.scaled(face_shade(kind)).to_bgra();
        fill_polygon(pixels, spec, scale, &polygon, color);
    }
}

/// Fill a polygon given in logical points, clipped to the frame.
/// Pixel centres decide coverage; deterministic by construction.
fn fill_polygon(pixels: &mut [u8], spec: FrameSpec, scale: f64, polygon: &[Point], color: [u8; 4]) {
    if polygon
        .iter()
        .any(|p| !p.x.is_finite() || !p.y.is_finite())
        || !scale.is_finite()
        || scale <= 0.0
    {
        return;
    }
    let min_x = polygon.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
    let max_x = polygon
        .iter()
        .map(|p| p.x)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = polygon.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
    let max_y = polygon
        .iter()
        .map(|p| p.y)
        .fold(f64::NEG_INFINITY, f64::max);
    let x0 = (min_x * scale).floor().clamp(0.0, spec.width as f64) as u32;
    let y0 = (min_y * scale).floor().clamp(0.0, spec.height as f64) as u32;
    let x1 = (max_x * scale).ceil().clamp(0.0, spec.width as f64) as u32;
    let y1 = (max_y * scale).ceil().clamp(0.0, spec.height as f64) as u32;
    let stride = spec.width as usize * 4;
    for y in y0..y1 {
        let py = (y as f64 + 0.5) / scale;
        for x in x0..x1 {
            let px = (x as f64 + 0.5) / scale;
            if point_in_polygon(polygon, px, py) {
                let at = y as usize * stride + x as usize * 4;
                pixels[at..at + 4].copy_from_slice(&color);
            }
        }
    }
}

/// Fill `rect` inset by `inset` pixels on every side, clipped to the
/// frame. Edges round to the nearest pixel; a positive rect always
/// paints at least one pixel.
fn fill_rect(pixels: &mut [u8], spec: FrameSpec, rect: Rect, inset: f64, color: [u8; 4]) {
    if !rect.x.is_finite() || !rect.y.is_finite() || !rect.w.is_finite() || !rect.h.is_finite() {
        return;
    }
    let x0 = (rect.x + inset).round().clamp(0.0, spec.width as f64) as u32;
    let y0 = (rect.y + inset).round().clamp(0.0, spec.height as f64) as u32;
    let mut x1 = (rect.x + rect.w - inset)
        .round()
        .clamp(0.0, spec.width as f64) as u32;
    let mut y1 = (rect.y + rect.h - inset)
        .round()
        .clamp(0.0, spec.height as f64) as u32;
    if x0 >= spec.width || y0 >= spec.height {
        return;
    }
    x1 = x1.max(x0 + 1).min(spec.width);
    y1 = y1.max(y0 + 1).min(spec.height);
    let stride = spec.width as usize * 4;
    for y in y0..y1 {
        let row = y as usize * stride;
        let span = &mut pixels[row + x0 as usize * 4..row + x1 as usize * 4];
        for pixel in span.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&color);
        }
    }
}

/// Full-window proof shot (`--shot`): the whole 1440x900 layout —
/// header, search, pills, sidebar, marble tiles, footer — painted
/// on the CPU from the same tokens, frame layout and marble field
/// as the GPUI view, so CI can upload a visual-proof artifact
/// without a window. Text rasterizes the same bundled custom
/// fonts as the window (Source Serif 4 Display + Inter, OFL;
/// see `crate::fonts`), so glyphs match the GPUI view.
pub const SHOT_WIDTH: u32 = 1440;
pub const SHOT_HEIGHT: u32 = 900;

type Col = [u8; 3];

fn hex_col(hex: u32) -> Col {
    [
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    ]
}

fn lerp_col(a: Col, b: Col, t: f32) -> Col {
    let t = t.clamp(0.0, 1.0);
    [
        (f32::from(a[0]) + (f32::from(b[0]) - f32::from(a[0])) * t).round() as u8,
        (f32::from(a[1]) + (f32::from(b[1]) - f32::from(a[1])) * t).round() as u8,
        (f32::from(a[2]) + (f32::from(b[2]) - f32::from(a[2])) * t).round() as u8,
    ]
}

fn scale_col(color: Col, factor: f32) -> Col {
    [
        (f32::from(color[0]) * factor).clamp(0.0, 255.0) as u8,
        (f32::from(color[1]) * factor).clamp(0.0, 255.0) as u8,
        (f32::from(color[2]) * factor).clamp(0.0, 255.0) as u8,
    ]
}

/// Signed distance to a rounded rect (negative inside), the
/// `sdf_rrect` of the upstream shader.
fn rrect_sdf(px: f64, py: f64, rect: Rect, radius: f64) -> f64 {
    let radius = radius.min(rect.w * 0.5).min(rect.h * 0.5).max(0.0);
    let qx = (px - rect.x - rect.w * 0.5).abs() - (rect.w * 0.5 - radius);
    let qy = (py - rect.y - rect.h * 0.5).abs() - (rect.h * 0.5 - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}

/// Linear-light RGB (shader coefficients) to sRGB bytes.
fn lin_col(rgb: [f32; 3]) -> Col {
    rgb.map(|c| {
        let c = c.clamp(0.0, 1.0);
        let srgb = if c <= 0.003_130_8 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round() as u8
    })
}

fn mix_lin(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn add_lin(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale_lin(a: [f32; 3], factor: f32) -> [f32; 3] {
    [a[0] * factor, a[1] * factor, a[2] * factor]
}

/// RGBA canvas for the shot renderer; sRGB bytes, source-over.
struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32, background: Col) -> Self {
        // Checked size: an overflowing spec gets an empty
        // canvas every painter clips against, never a wrap.
        let count = (width as usize)
            .checked_mul(height as usize)
            .unwrap_or(0);
        let pixels = [background[0], background[1], background[2], 255].repeat(count);
        Self {
            width,
            height,
            pixels,
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: Col, alpha: f32) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let alpha = alpha.clamp(0.0, 1.0);
        let at = (y as usize * self.width as usize + x as usize) * 4;
        for channel in 0..3 {
            let under = f32::from(self.pixels[at + channel]);
            self.pixels[at + channel] =
                (under + (f32::from(color[channel]) - under) * alpha).round() as u8;
        }
    }

    /// Iteration bounds for a shape spanning `min..max` on one
    /// axis, clipped to the canvas: painters never walk pixels
    /// they cannot paint, however large or non-finite the
    /// shape's bounds are.
    fn clip_axis(&self, min: f64, max: f64, horizontal: bool) -> (i32, i32) {
        let limit = if horizontal {
            self.width
        } else {
            self.height
        } as i32;
        let lo = if min.is_finite() {
            (min.floor() as i64).clamp(0, i64::from(limit)) as i32
        } else if min > 0.0 {
            limit
        } else {
            0
        };
        let hi = if max.is_finite() {
            (max.ceil() as i64).clamp(0, i64::from(limit)) as i32
        } else if max > 0.0 {
            limit
        } else {
            0
        };
        (lo, hi.max(lo))
    }

    /// Add linear-light colour to a pixel (halo is additive
    /// upstream: it only adds, so it may cross other cells).
    fn add_lin(&mut self, x: i32, y: i32, color: [f32; 3]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        let under = [
            self.pixels[at],
            self.pixels[at + 1],
            self.pixels[at + 2],
        ];
        let lin = |byte: u8| {
            let v = f32::from(byte) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let summed = lin_col([
            lin(under[0]) + color[0],
            lin(under[1]) + color[1],
            lin(under[2]) + color[2],
        ]);
        self.pixels[at..at + 3].copy_from_slice(&summed);
    }

    fn rounded_rect(&mut self, rect: Rect, radius: f64, color: Col, alpha: f32) {
        self.gradient_rect(rect, radius, color, color, false, alpha);
    }

    fn gradient_rect(
        &mut self,
        rect: Rect,
        radius: f64,
        from: Col,
        to: Col,
        horizontal: bool,
        alpha: f32,
    ) {
        let (x0, x1) = self.clip_axis(rect.x, rect.x + rect.w, true);
        let (y0, y1) = self.clip_axis(rect.y, rect.y + rect.h, false);
        for y in y0..y1 {
            for x in x0..x1 {
                let local_x = f64::from(x) + 0.5 - rect.x;
                let local_y = f64::from(y) + 0.5 - rect.y;
                if local_x < 0.0 || local_y < 0.0 || local_x > rect.w || local_y > rect.h {
                    continue;
                }
                let corner_x = local_x.min(rect.w - local_x);
                let corner_y = local_y.min(rect.h - local_y);
                if corner_x < radius && corner_y < radius {
                    let dx = radius - corner_x;
                    let dy = radius - corner_y;
                    if dx * dx + dy * dy > radius * radius {
                        continue;
                    }
                }
                let t = if horizontal {
                    (local_x / rect.w.max(1.0)) as f32
                } else {
                    (local_y / rect.h.max(1.0)) as f32
                };
                self.blend(x, y, lerp_col(from, to, t), alpha);
            }
        }
    }

    /// Inside-edge band of `width` points following the rounded
    /// outline (signed-distance, so corners curve with the tile
    /// instead of squaring off where the straight edges meet).
    fn stroke_rounded_rect_band(
        &mut self,
        rect: Rect,
        radius: f64,
        width: f64,
        color: Col,
        alpha: f32,
    ) {
        let (x0, x1) = self.clip_axis(rect.x, rect.x + rect.w, true);
        let (y0, y1) = self.clip_axis(rect.y, rect.y + rect.h, false);
        for y in y0..y1 {
            for x in x0..x1 {
                let d = rrect_sdf(f64::from(x) + 0.5, f64::from(y) + 0.5, rect, radius);
                // Coverage: anti-aliased at both band edges.
                let cover = ((0.5 - d).clamp(0.0, 1.0) * (d + width + 0.5).clamp(0.0, 1.0)) as f32;
                if cover > 0.0 {
                    self.blend(x, y, color, alpha * cover);
                }
            }
        }
    }

    fn stroke_rounded_rect(&mut self, rect: Rect, radius: f64, color: Col, alpha: f32) {
        self.stroke_rounded_rect_band(rect, radius, 1.2, color, alpha);
    }

    /// Soft light a vessel throws outside its outline
    /// (`halo_fs` upstream): additive, two exponential
    /// falloffs over a 34pt reach, SDF radius 6, red hue
    /// `(0.40, 0.010, 0.018)` or white `(0.30, 0.26, 0.24)`
    /// for the picked halo. Painted after the tiles: it only
    /// adds, so it may cross other cells.
    fn glow_rounded_rect(&mut self, rect: Rect, _radius: f64, white: bool, strength: f32) {
        let reach = 34.0;
        let (x0, x1) = self.clip_axis(rect.x - reach, rect.x + rect.w + reach, true);
        let (y0, y1) = self.clip_axis(rect.y - reach, rect.y + rect.h + reach, false);
        let hue = if white {
            [0.30, 0.26, 0.24]
        } else {
            [0.40, 0.010, 0.018]
        };
        for y in y0..y1 {
            for x in x0..x1 {
                let d = rrect_sdf(f64::from(x) + 0.5, f64::from(y) + 0.5, rect, 6.0);
                if d <= 0.0 || d >= reach {
                    continue;
                }
                let fall = (0.55 * (-d / 4.5).exp() + 0.45 * (-d / 15.0).exp())
                    * (1.0 - smoothstep(14.0, reach as f32, d as f32) as f64);
                self.add_lin(x, y, scale_lin(hue, strength * fall as f32));
            }
        }
    }

    fn fill_polygon(&mut self, points: &[Point], color: Col, alpha: f32) {
        if points.len() < 3 {
            return;
        }
        let min_x = points.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let max_x = points.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
        let min_y = points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
        let (x0, x1) = self.clip_axis(min_x, max_x, true);
        let (y0, y1) = self.clip_axis(min_y, max_y, false);
        for y in y0..y1 {
            for x in x0..x1 {
                if point_in_polygon(points, f64::from(x) + 0.5, f64::from(y) + 0.5) {
                    self.blend(x, y, color, alpha);
                }
            }
        }
    }

    fn stroke_polyline(&mut self, points: &[Point], width: f64, color: Col, alpha: f32) {
        for pair in points.windows(2) {
            self.stroke_segment(pair[0], pair[1], width, color, alpha);
        }
    }

    fn stroke_segment(&mut self, a: Point, b: Point, width: f64, color: Col, alpha: f32) {
        let half = width.max(0.6) / 2.0;
        let min_x = a.x.min(b.x) - half - 1.0;
        let max_x = a.x.max(b.x) + half + 1.0;
        let min_y = a.y.min(b.y) - half - 1.0;
        let max_y = a.y.max(b.y) + half + 1.0;
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let length_sq = (dx * dx + dy * dy).max(f64::EPSILON);
        let (x0, x1) = self.clip_axis(min_x, max_x, true);
        let (y0, y1) = self.clip_axis(min_y, max_y, false);
        for y in y0..y1 {
            for x in x0..x1 {
                let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                let t = (((px - a.x) * dx + (py - a.y) * dy) / length_sq).clamp(0.0, 1.0);
                let dist = ((px - (a.x + dx * t)).powi(2) + (py - (a.y + dy * t)).powi(2)).sqrt();
                if dist <= half + 0.5 {
                    let coverage = ((half + 0.5 - dist) / 1.0).clamp(0.0, 1.0) as f32;
                    self.blend(x, y, color, alpha * coverage);
                }
            }
        }
    }
}

/// Text width by real bundled-font advances (`crate::fonts`).
fn text_width(face: Face, text: &str, size: f64) -> f64 {
    crate::fonts::measure(face, text, size)
}

/// Draw bundled-font text with its cap top at `y`; returns width.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    canvas: &mut Canvas,
    x: f64,
    y: f64,
    size: f64,
    color: Col,
    alpha: f32,
    face: Face,
    text: &str,
) -> f64 {
    crate::fonts::draw(face, x, y, size, text, &mut |px, py, coverage| {
        canvas.blend(px, py, color, alpha * coverage);
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_text_right(
    canvas: &mut Canvas,
    right: f64,
    y: f64,
    size: f64,
    color: Col,
    alpha: f32,
    face: Face,
    text: &str,
) {
    draw_text(
        canvas,
        right - text_width(face, text, size),
        y,
        size,
        color,
        alpha,
        face,
        text,
    );
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// How one tile body is painted (shader vessel flags).
#[derive(Clone, Copy)]
struct TilePaint {
    level: f64,
    alpha: f32,
    /// Surface stir; bubbles only rise above 0.03 (shader).
    stir: f64,
    hot: bool,
    picked: bool,
    group: bool,
    outer: bool,
    rest: bool,
    /// Dry glass (level and goal both zero, not group/REST):
    /// tinted glass with the gradient-noise web.
    dry: bool,
}

/// One marble tile body, the vessel shader on the CPU: group
/// frame glass, dry tinted glass with the exact gradient-noise
/// web, or a wet vessel — dark air, bright surface face band,
/// saturated red below with caustic ridges, depth clouds and
/// stir-gated bubbles — finished with the SDF edge ring and
/// the picked band. `seed` folds to 5 bits like the shader.
fn marble_tile(canvas: &mut Canvas, rect: Rect, seed: u64, dry_hex: u32, paint: TilePaint) {
    let level = paint.level;
    let radius = vessel_radius_for(rect.w, rect.h, level, paint.group, paint.outer);
    let vessel = Vessel::with_level(rect.w, rect.h, level);
    let wet = !paint.group && level > 0.0015;
    let small = rect.w.min(rect.h);
    let fine = fine_factor(small as f32);
    let reach = (rect.h * 0.9).clamp(40.0, 420.0);
    let seed_bits = (seed % 32) as f32;
    // Frozen clock turn for the caustic drift.
    let turn = FROZEN_CLOCK / 8.0;
    let drift = (std::f32::consts::TAU * turn).sin() * 0.9;
    let tint_lin = {
        let c = Rgba::from_hex(dry_hex);
        [c.r, c.g, c.b]
    };
    let (x0, x1) = canvas.clip_axis(rect.x, rect.x + rect.w, true);
    let (y0, y1) = canvas.clip_axis(rect.y, rect.y + rect.h, false);
    for y in y0..y1 {
        for x in x0..x1 {
            let px = f64::from(x) + 0.5;
            let py = f64::from(y) + 0.5;
            let local_x = px - rect.x;
            let local_y = py - rect.y;
            let d = rrect_sdf(px, py, rect, radius);
            if d > 0.0 {
                continue;
            }
            // SDF inset: distance to the rounded outline, the
            // shader's `inset = max(-d, 0)` for wall/edge terms.
            let inset = (-d).max(0.0) as f32;
            let down = (local_y / rect.h.max(1.0)) as f32;
            let (front, back) = vessel.surface_at(
                local_x,
                rect.w,
                rect.h,
                [0.0; 3],
                paint.stir,
                f64::from(seed_bits),
                f64::from(turn),
                0.5,
            );
            let in_liquid = wet && local_y >= front;
            let in_face = wet && !in_liquid && local_y >= back;
            let mut color: [f32; 3] = if paint.group {
                let mut c = mix_lin(
                    [0.0072, 0.0050, 0.0055],
                    [0.0052, 0.0036, 0.0040],
                    down,
                );
                if paint.hot {
                    c = scale_lin(c, 1.7);
                }
                c
            } else if paint.dry {
                // Dry glass: tint falloff, wall shade, exact web.
                let shade = 0.84 + 0.16 * smoothstep(0.0, 25.0, inset);
                let mut c = scale_lin(tint_lin, (0.9 - 0.52 * down) * shade);
                let detail = detail_fade(small as f32, local_y as f32);
                if detail > 0.0 {
                    let web = marble_web(seed_bits, local_x as f32, local_y as f32, small as f32);
                    let ivory = [1.0, 0.72, 0.55];
                    let tint_len =
                        (tint_lin[0].powi(2) + tint_lin[1].powi(2) + tint_lin[2].powi(2))
                            .sqrt()
                            .max(f32::EPSILON);
                    let norm = [
                        tint_lin[0] / tint_len,
                        tint_lin[1] / tint_len,
                        tint_lin[2] / tint_len,
                    ];
                    c = scale_lin(c, 1.0 - detail + detail * (0.72 + web.mist * 0.6));
                    c = add_lin(
                        c,
                        scale_lin(
                            mix_lin(ivory, norm, 0.45),
                            detail * (0.018 * (-web.trunk * 10.0).exp() + 0.076 * web.web),
                        ),
                    );
                }
                let gleam = (-0.014
                    * ((local_x - rect.w * 0.21).powi(2) + local_y.powi(2)).sqrt() as f32)
                    .exp();
                c = add_lin(
                    c,
                    scale_lin([1.0, 0.72, 0.55], 0.012 * gleam + 0.026 * (-inset * 0.27).exp()),
                );
                scale_lin(c, 0.78 + 0.22 * smoothstep(13.0, 52.0, local_y as f32))
            } else {
                // Wet vessel glass (air above the surface).
                let tone = 0.80 + 0.40 * hash1(seed_bits + 3.0);
                let mut c = scale_lin(
                    mix_lin(
                        [0.0205, 0.0150, 0.0160],
                        [0.0085, 0.0060, 0.0066],
                        smoothstep(0.0, 1.0, down),
                    ),
                    tone,
                );
                c = scale_lin(
                    c,
                    0.62 + 0.38 * smoothstep(0.0, 0.22 * small as f32 + 2.0, inset),
                );
                let glow_r = ((local_x / (rect.w * 0.55).max(1.0)).powi(2)
                    + (local_y / (rect.h * 0.35 + 14.0)).powi(2))
                .sqrt() as f32;
                c = add_lin(c, scale_lin([1.0, 1.0, 1.0], fine * 0.0065 * (-glow_r * 1.6).exp()));
                if paint.rest {
                    c = scale_lin(c, 0.5);
                }
                if paint.hot {
                    c = scale_lin(c, 1.6);
                }
                if wet && !vessel.brim {
                    let over = (back - local_y).max(0.0) as f32;
                    let glow = air_glow(over, small as f32);
                    let level_fade = smoothstep(0.0, 0.04, level as f32);
                    c = add_lin(
                        c,
                        scale_lin([glow.r, glow.g, glow.b], level_fade),
                    );
                }
                c
            };
            if in_liquid {
                let sunk = (local_y - front.max(0.0)).max(0.0) as f32;
                let mut blood = mix_lin(
                    [0.86, 0.018, 0.030],
                    [0.42, 0.0040, 0.014],
                    smoothstep(0.0, (reach * 0.42) as f32, sunk),
                );
                blood = mix_lin(
                    blood,
                    [0.050, 0.0009, 0.0042],
                    smoothstep((reach * 0.22) as f32, reach as f32, sunk),
                );
                // Thick in the middle, thin at the glass (SDF wall).
                let wall = (-inset / (3.0 + small as f32 * 0.045)).exp();
                blood = mix_lin(blood, scale_lin(blood, 0.42), wall * 0.75);
                if fine > 0.0 {
                    // Caustic ridge: two gradient-noise fields
                    // whose sum crosses 1.
                    let gx = local_x as f32 * 0.030 + seed_bits;
                    let gy = sunk * 0.030 + seed_bits;
                    let cos_turn = (std::f32::consts::TAU * turn).cos();
                    let n1 = gradient_noise(
                        gx + drift,
                        gy * 1.7 + cos_turn * 0.6,
                    );
                    let (tx, ty) = turned(gx, gy);
                    let n2 = gradient_noise(tx * 2.1 - cos_turn * 0.8, ty * 2.1 + drift);
                    let ridge = (1.0 - (n1 + n2 - 1.0).abs() * 2.6).clamp(0.0, 1.0);
                    blood = add_lin(
                        blood,
                        scale_lin(
                            [0.60, 0.040, 0.035],
                            fine * ridge.powi(3) * (-sunk / (reach as f32 * 0.20)).exp() * 0.62,
                        ),
                    );
                    // Slow darker clouds in the depth.
                    let (hx, hy) = turned(local_x as f32, local_y as f32 * 1.4);
                    let h2x = hx * 0.011 + seed_bits * 3.0 + drift * 0.25;
                    let h2y = hy * 0.011 + seed_bits * 3.0;
                    let (thx, thy) = turned(h2x, h2y);
                    let cloud = 0.68 * gradient_noise(h2x, h2y)
                        + 0.32 * gradient_noise(thx * 2.3, thy * 2.3);
                    blood = scale_lin(
                        blood,
                        1.0 - fine * 0.36 * smoothstep(0.30, 0.80, cloud),
                    );
                    // Bubbles, gated by stir: a settled vessel
                    // has none. Five rising rings, frozen clock.
                    if paint.stir > 0.03 {
                        for i in 0..5 {
                            let h = hash1(seed_bits * 7.0 + i as f32 * 13.7);
                            let rise = (turn * (1 + i % 3) as f32 + h).fract();
                            let bx = (0.08 + 0.84 * hash1(h * 91.0)) as f64 * rect.w
                                + (f64::from(rise) * 19.0 + f64::from(h) * 6.0).sin() * 3.0;
                            let by = rect.h - f64::from(rise) * (rect.h - front);
                            let br = 1.1 + 2.4 * f64::from(hash1(h * 37.0));
                            let dist =
                                ((local_x - bx).powi(2) + (local_y - by).powi(2)).sqrt() as f32;
                            let ring = (1.0
                                - smoothstep(br as f32, br as f32 + 0.7, dist))
                                * (0.25
                                    + 0.75
                                        * smoothstep(br as f32 * 0.4, br as f32, dist));
                            blood = add_lin(
                                blood,
                                scale_lin(
                                    [0.75, 0.16, 0.13],
                                    ring * smoothstep(0.03, 0.3, paint.stir as f32)
                                        * (1.0 - smoothstep(0.9, 1.0, rise))
                                        * smoothstep(0.0, 0.06, rise),
                                ),
                            );
                        }
                    }
                }
                if !vessel.brim {
                    let glow = skin_glow_fine(sunk, fine);
                    blood = add_lin(blood, [glow.r, glow.g, glow.b]);
                }
                if paint.hot {
                    blood = scale_lin(blood, 1.22);
                }
                color = blood;
            } else if in_face {
                let across = ((local_y - back) / (front - back).max(0.5)) as f32;
                let skin = skin_color(across);
                color = [skin.r, skin.g, skin.b];
            }
            // Reflections on the front of the glass.
            if !paint.group && fine > 0.0 {
                let wet_k = if in_liquid || in_face { 1.0 } else { 0.0 };
                let streak = smoothstep(3.0, 7.0, local_x as f32)
                    * (1.0 - smoothstep(8.0, (13.0 + rect.w * 0.02) as f32, local_x as f32))
                    * smoothstep(5.0, 30.0, local_y as f32)
                    * smoothstep(5.0, 60.0, (rect.h - local_y) as f32);
                color = add_lin(
                    color,
                    scale_lin(
                        [1.0, 0.72, 0.70],
                        fine * streak * (0.0045 + (0.055 - 0.0045) * wet_k),
                    ),
                );
                color = add_lin(
                    color,
                    scale_lin(
                        [1.0, 0.75, 0.72],
                        fine * (-(local_y as f32) / 5.0).exp() * (0.004 + (0.045 - 0.004) * wet_k),
                    ),
                );
            }
            // Edge ring: the outer 1pt band inside the outline.
            let aa = 0.5f32;
            let inside = (0.5 - d as f32 / (2.0 * aa)).clamp(0.0, 1.0);
            let rim = (0.5 - (d as f32 + 1.0) / (2.0 * aa)).clamp(0.0, 1.0);
            let ring = (inside - rim).clamp(0.0, 1.0);
            if ring > 0.0 {
                let mut edge = mix_lin([0.056, 0.040, 0.042], [0.022, 0.015, 0.016], down);
                if paint.group && !paint.outer {
                    edge = scale_lin(edge, 0.62);
                }
                let wet_k = if in_liquid || in_face { 0.85 } else { 0.0 };
                edge = mix_lin(
                    edge,
                    mix_lin(
                        [1.0, 0.13, 0.11],
                        [0.30, 0.006, 0.016],
                        smoothstep(0.0, 0.9, down),
                    ),
                    wet_k,
                );
                if paint.dry {
                    edge = mix_lin(
                        edge,
                        add_lin(scale_lin(color, 2.35), [0.070, 0.045, 0.04]),
                        0.70,
                    );
                }
                if paint.hot {
                    edge = mix_lin(edge, [0.62, 0.50, 0.47], 0.62);
                }
                color = mix_lin(
                    color,
                    edge,
                    ring * (0.35 + 0.65 * smoothstep(4.0, 14.0, small as f32)),
                );
            }
            // Picked band: 2.25pt inside the edge, bone.
            if paint.picked {
                let band = (0.5 - (d as f32 + 2.25) / (2.0 * aa)).clamp(0.0, 1.0);
                color = mix_lin(color, [0.93, 0.85, 0.80], (inside - band).clamp(0.0, 1.0));
            }
            canvas.blend(x, y, lin_col(color), paint.alpha);
        }
    }
}

/// Blood drop: logo (level `None`, full) or gauge. The gauge
/// level is the cleanup share (`shown / focus bytes` upstream);
/// the surface sits at `0.936 - 0.896 * level` of the height
/// with a swelling meniscus, translucent red glass above it and
/// a bright wine body below — the flow shader's drop mode,
/// frozen at a fixed clock phase for the shot. The drop body is
/// ~73% of the box width, not the full box.
fn paint_drop(canvas: &mut Canvas, rect: Rect, level: Option<f64>, clock: f32) {
    // `clock` is seconds on the 8-second flow clock (the
    // shader's `t`); the shot passes FROZEN_CLOCK.
    let t = clock;
    let (x0, x1) = canvas.clip_axis(rect.x, rect.x + rect.w, true);
    let (y0, y1) = canvas.clip_axis(rect.y, rect.y + rect.h, false);
    for y in y0..y1 {
        for x in x0..x1 {
            let u = ((f64::from(x) + 0.5 - rect.x) / rect.w.max(1.0)) as f32;
            let v = ((f64::from(y) + 0.5 - rect.y) / rect.h.max(1.0)) as f32;
            let (color, cover) = match level {
                None => {
                    // Logo mode: pointed neck over a round belly.
                    let h = [(u - 0.5), (v - 0.635) * 1.065];
                    let neck = (-h[1] / 0.65).clamp(0.0, 1.0);
                    let r = 0.361 * (1.0 - smoothstep(0.0, 1.0, neck));
                    let d = if h[1] < 0.0 {
                        h[0].abs() - r
                    } else {
                        (h[0] * h[0] + h[1] * h[1]).sqrt() - 0.361
                    };
                    let cover = 1.0 - smoothstep(-0.022, 0.016, d);
                    let mut c = mix_lin(
                        [1.0, 0.125, 0.11],
                        [0.24, 0.0005, 0.014],
                        smoothstep(0.20, 0.93, v + 0.23 * h[0]),
                    );
                    c = add_lin(
                        c,
                        scale_lin([0.28, 0.001, 0.04], (-(v - 0.44).abs() * 7.0).exp()),
                    );
                    let arc = ((h[0] * h[0] + h[1] * h[1]).sqrt() - 0.245).abs();
                    let shine = (1.0 - smoothstep(0.011, 0.039, arc))
                        * smoothstep(0.04, 0.11, -h[0])
                        * smoothstep(-0.15, -0.076, h[1]);
                    c = add_lin(c, scale_lin([1.0, 0.72, 0.62], shine));
                    (c, cover)
                }
                Some(level) => {
                    let level = level.clamp(0.0, 1.0) as f32;
                    // Rounded belly, taper with continuous tangent
                    // at the equator.
                    let h = [(u - 0.5), (v - 0.615) * 1.145];
                    let neck = (-h[1] / 0.67).clamp(0.0, 1.0);
                    let radius = 0.364 * (1.0 - neck * neck * (2.14 - 1.14 * neck));
                    let d = if h[1] < 0.0 {
                        (h[0].abs() - radius) * 0.85
                    } else {
                        (h[0] * h[0] + h[1] * h[1]).sqrt() - 0.364
                    }
                    .max(-h[1] - 0.67);
                    let cover = 1.0 - smoothstep(-0.008, 0.008, d);
                    if cover <= 0.0 {
                        continue;
                    }
                    let edge = (-d).max(0.0);
                    let xn = h[0] / radius.max(0.014);
                    let mut surface = 0.936 - 0.896 * level;
                    let swell = (level.min(1.0 - level) * 12.0).min(1.0);
                    surface += swell
                        * (0.018 * (6.7 * u + std::f32::consts::PI * t).sin()
                            + 0.010 * (10.0 * u - 2.356_19 * t).sin()
                            - 0.026 * xn * xn);
                    let lip = 0.041 * (1.0 - xn * xn).max(0.0).sqrt() * swell;
                    let depth = v - surface;
                    let wet = smoothstep(-0.006, 0.006, depth + lip)
                        * if level > 0.0001 { 1.0 } else { 0.0 };
                    let ridge = (-(depth - lip).abs() * 145.0).exp();
                    let spec = (-(depth + lip).abs() * 108.0).exp();
                    // Dark translucent glass, lit on the shoulders.
                    let mut c = add_lin(
                        [0.018, 0.001, 0.005],
                        scale_lin([0.118, 0.005, 0.014], 0.45 + 0.4 * xn),
                    );
                    c = add_lin(
                        c,
                        scale_lin(
                            [0.24, 0.044, 0.054],
                            (-9.0 * edge).exp() * smoothstep(0.2, 0.72, -xn),
                        ),
                    );
                    // Wine body: bright at the surface, still
                    // saturated at the belly.
                    let mut wine = mix_lin(
                        [0.93, 0.006, 0.026],
                        [0.19, 0.0009, 0.009],
                        smoothstep(0.0, 0.45, depth),
                    );
                    wine = add_lin(
                        wine,
                        scale_lin(
                            [0.94, 0.009, 0.031],
                            0.39 * (-(h[1] - 0.277).abs() * 14.0).exp(),
                        ),
                    );
                    wine = scale_lin(wine, 0.54 + 0.46 * smoothstep(0.0, 0.096, edge));
                    let face = mix_lin(
                        [1.0, 0.039, 0.055],
                        [1.0, 0.30, 0.23],
                        (0.48 - xn * 0.48).clamp(0.0, 1.0),
                    );
                    wine = mix_lin(wine, face, 1.0 - smoothstep(-0.004, 0.005, depth - lip));
                    let lit = add_lin(
                        wine,
                        scale_lin([1.0, 0.39, 0.25], 0.43 * ridge + 0.49 * spec),
                    );
                    c = mix_lin(c, lit, wet);
                    // Rising bubbles, frozen mid-rise.
                    for j in 0..7 {
                        let u0 = j as f32 * 0.618_034;
                        let age = (t * 0.25 + u0).fract();
                        let bubble = [
                            0.5 + 0.24 * (u0 * 18.0 + age * 2.0).sin(),
                            0.925 + (surface + 0.05 - 0.925) * age,
                        ];
                        let dist = (((u - bubble[0]) * rect.w as f32).powi(2)
                            + ((v - bubble[1]) * rect.h as f32).powi(2))
                        .sqrt();
                        c = add_lin(
                            c,
                            scale_lin(
                                [1.0, 0.35, 0.23],
                                (-dist * dist * 0.88).exp()
                                    * wet
                                    * (age * std::f32::consts::PI).sin(),
                            ),
                        );
                    }
                    // Curved light sources on the outer glass.
                    let left = smoothstep(0.18, 0.31, -h[0] + 0.19 * neck)
                        * smoothstep(0.21, 0.31, v)
                        * (1.0 - smoothstep(0.50, 0.57, v));
                    let right = smoothstep(0.1, 0.23, h[0])
                        * smoothstep(0.60, 0.68, v)
                        * (1.0 - smoothstep(0.80, 0.85, v));
                    let shine = (-((edge - 0.050) * 84.0).powi(2)).exp() * left
                        + (-((edge - 0.064) * 82.0).powi(2)).exp() * right;
                    c = add_lin(c, scale_lin([1.0, 0.72, 0.64], shine * 0.89));
                    c = add_lin(c, scale_lin([0.97, 0.105, 0.094], (-edge * 112.0).exp()));
                    c = add_lin(
                        c,
                        scale_lin(
                            [0.53, 0.105, 0.09],
                            (-(edge - 0.029).abs() * 96.0).exp() * smoothstep(0.14, 0.34, h[1]),
                        ),
                    );
                    (c, cover)
                }
            };
            if cover > 0.0 {
                canvas.blend(x, y, lin_col(color), cover);
            }
        }
    }
}

fn pill(canvas: &mut Canvas, rect: Rect, label: &str, selected: bool) {
    canvas.rounded_rect(
        rect,
        6.0,
        hex_col(if selected { PILL_ON_HEX } else { SOLID_HEX }),
        1.0,
    );
    let size = 12.0;
    draw_text(
        canvas,
        rect.x + (rect.w - text_width(Face::SansSemiBold, label, size)) / 2.0,
        rect.y + (rect.h - size) / 2.0,
        size,
        hex_col(BONE_HEX),
        if selected { 1.0 } else { 0.75 },
        Face::SansSemiBold,
        label,
    );
}

fn segmented(canvas: &mut Canvas, x: f64, y: f64, width: f64, labels: &[&str], selected: usize) {
    canvas.rounded_rect(Rect::new(x, y, width, 31.0), 9.0, hex_col(SOLID_HEX), 1.0);
    // Upstream size row: 100 MB cell +12, others -3 (look.blood).
    let base = (width - 6.0) / labels.len() as f64;
    let widths: Vec<f64> = labels
        .iter()
        .map(|label| {
            if *label == "100 MB" {
                base + 12.0
            } else if labels.contains(&"100 MB") {
                base - 3.0
            } else {
                base
            }
        })
        .collect();
    let mut cell_x = x + 3.0;
    for (index, label) in labels.iter().enumerate() {
        let each = widths[index];
        if index == selected {
            canvas.rounded_rect(
                Rect::new(cell_x, y + 3.0, each, 25.0),
                6.0,
                hex_col(PILL_ON_HEX),
                1.0,
            );
        }
        draw_text(
            canvas,
            cell_x + (each - text_width(Face::SansSemiBold, label, 12.0)) / 2.0,
            y + 9.5,
            12.0,
            hex_col(BONE_HEX),
            if index == selected { 1.0 } else { 0.75 },
            Face::SansSemiBold,
            label,
        );
        cell_x += each;
    }
}

fn collect_files<'a>(node: &'a Node, out: &mut Vec<(&'a str, u64)>) {
    for file in &node.loose {
        if file.bytes > 0 {
            out.push((&file.name, file.bytes));
        }
    }
    for child in &node.children {
        collect_files(child, out);
    }
}

/// Paint the flat map cells into `map` (window coordinates).
fn shot_tiles(canvas: &mut Canvas, disk: &Disk, map: Rect, now: u64) {
    shot_tiles_selected(canvas, disk, map, now, &[])
}

fn shot_tiles_selected(
    canvas: &mut Canvas,
    disk: &Disk,
    map: Rect,
    now: u64,
    selected: &[std::path::PathBuf],
) {
    let cells = layout_frames(
        &disk.root,
        Rect::new(0.0, 0.0, map.w, map.h),
        FrameOptions::default(),
    );
    let at = |rect: Rect| Rect::new(map.x + rect.x, map.y + rect.y, rect.w, rect.h);
    let picked = |cell: &FrameCell| {
        selected
            .iter()
            .any(|path| path == &cell.path || path == &cell.deep_path)
    };
    // Tile bodies first (upstream `vessels` order).
    for cell in &cells {
        let rect = at(cell.rect);
        let dry = if cell.is_dir || cell.is_rest {
            GLASS_TINT
        } else {
            dry_tint(&cell.name)
        };
        marble_tile(
            canvas,
            rect,
            seed_of(&cell.path.to_string_lossy()),
            dry,
            TilePaint {
                level: if cell.is_group { 0.0 } else { cell.level() },
                alpha: 1.0,
                // Settled shot: no stir, so no bubbles.
                stir: 0.0,
                hot: false,
                picked: picked(cell),
                group: cell.is_group,
                outer: cell.depth == 0,
                rest: cell.is_rest,
                dry: !cell.is_group && !cell.is_rest && cell.level() <= 0.0,
            },
        );
    }
    // Halo pass after the tiles, additive: light wet vessels
    // throw on their neighbours (upstream strength by level
    // and size; only cells at level >= 0.12 and 700 sq pt).
    for cell in &cells {
        if !cell.is_group && cell.level() >= 0.12 && cell.rect.w * cell.rect.h >= 700.0 {
            let rect = at(cell.rect);
            let size = (rect.w.min(rect.h) / 90.0).min(1.0);
            let strength = 0.48 * (0.25 + 0.75 * cell.level().min(1.0)) * (0.30 + 0.70 * size);
            canvas.glow_rounded_rect(rect, 6.0, false, strength as f32);
        }
    }
    // Picked white halo, strength alpha * 0.6 (the picked band
    // itself is in the tile body).
    for cell in &cells {
        if picked(cell) {
            canvas.glow_rounded_rect(at(cell.rect), 6.0, true, 0.6);
        }
    }
    // Labels last (upstream label pass conditions): a group
    // needs a head, a leaf needs 46x22, and the rect must be
    // wider than 40.
    for cell in &cells {
        let rect = at(cell.rect);
        if cell.is_group && !cell.head {
            continue;
        }
        if !cell.is_group && (rect.w < 46.0 || rect.h < 22.0) {
            continue;
        }
        if rect.w <= 40.0 {
            continue;
        }
        shot_label(canvas, disk, cell, rect, now);
    }
}

/// One cell label, upstream `label`: hero form on a large
/// cleanup tile, generic name/size otherwise. A REST label
/// that does not fit whole is suppressed entirely.
fn shot_label(canvas: &mut Canvas, disk: &Disk, cell: &FrameCell, rect: Rect, now: u64) {
    let item = disk
        .items
        .iter()
        .find(|item| item.path == cell.path || item.path == cell.deep_path);
    // Hero: not a group, not REST, over 174x111, bloat present,
    // and a cleanup item. Insets 14, rows at -100/-85, +20, +39.
    if !cell.is_group && !cell.is_rest && rect.w > 174.0 && rect.h > 111.0 && cell.bloat_bytes > 0 {
        if let Some(item) = item {
            let big = rect.w > 260.0 && rect.h > 150.0;
            let number = if big { 36.0 } else { 24.0 };
            let inset = 14.0;
            let room = rect.w - 2.0 * inset;
            let y = rect.y + rect.h - if big { 100.0 } else { 85.0 };
            let title = item_title(item, &disk.root.path);
            let detail = if item.kind == Kind::Tree {
                "Git worktree".to_string()
            } else {
                cell.name.clone()
            };
            let age = age_text(now.saturating_sub(item.newest) / 86_400);
            draw_text(
                canvas,
                rect.x + inset,
                y,
                14.0,
                hex_col(BONE_HEX),
                1.0,
                Face::SansSemiBold,
                &crate::fonts::fit(Face::SansSemiBold, &title, 14.0, room),
            );
            draw_text(
                canvas,
                rect.x + inset,
                y + 20.0,
                12.0,
                hex_col(BONE_HEX),
                0.80,
                Face::SansMedium,
                &crate::fonts::fit(
                    Face::SansMedium,
                    &format!("{detail}  ·  {age}"),
                    12.0,
                    room,
                ),
            );
            draw_text(
                canvas,
                rect.x + inset,
                y + 39.0,
                number,
                hex_col(BONE_HEX),
                1.0,
                Face::Serif,
                &size_text(cell.bytes),
            );
            return;
        }
    }
    let outer = cell.depth == 0;
    let size = if outer {
        12.5
    } else if !cell.is_group && rect.w > 140.0 && rect.h > 80.0 {
        13.0
    } else {
        11.0
    };
    let face = if cell.is_group {
        Face::SansSemiBold
    } else {
        Face::SansMedium
    };
    let left = rect.x
        + if cell.is_group {
            if outer { 9.0 } else { 6.0 }
        } else {
            7.0
        };
    let top = rect.y
        + if cell.is_group {
            if outer { 6.0 } else { 3.5 }
        } else if cell.level() > 0.5 {
            air_gap(rect.h) + 6.0
        } else {
            5.0
        };
    let bytes = size_text(cell.bytes);
    let small = if size > 12.0 { 11.5 } else { 10.0 };
    let wide = text_width(Face::Sans, &bytes, small);
    let room = rect.x + rect.w - left - 7.0;
    let side = cell.is_group && room > wide + 60.0;
    let name = cell.title.clone();
    let text = crate::fonts::fit(
        face,
        &name,
        size,
        if side { room - wide - 10.0 } else { room },
    );
    // REST suppression: a truncated remainder label says
    // nothing, so it (and its size) is not painted at all.
    if text.is_empty() || (cell.is_rest && text != name) {
        return;
    }
    let bright = if cell.is_rest {
        0.38
    } else if cell.is_group {
        if outer { 0.92 } else { 0.62 }
    } else {
        1.0
    };
    let line = size * 1.35;
    draw_text(
        canvas,
        left,
        top,
        size,
        hex_col(BONE_HEX),
        bright,
        face,
        &text,
    );
    if side {
        draw_text(
            canvas,
            rect.x + rect.w - 8.0 - wide,
            top + 0.5,
            small,
            hex_col(BONE_HEX),
            bright * 0.62,
            Face::Sans,
            &bytes,
        );
    } else if !cell.is_group && top + 2.0 * line < rect.y + rect.h && room > wide {
        draw_text(
            canvas,
            left,
            top + line,
            small,
            hex_col(BONE_HEX),
            bright * 0.91,
            Face::Sans,
            &bytes,
        );
    }
}

/// Funnel where the stream meets a slab (flow shader endpoint
/// mode): elliptical meniscus ring with a frozen ripple.
fn paint_funnel(canvas: &mut Canvas, center: Point, clock: f32) {
    let (x0, x1) = canvas.clip_axis(center.x - 42.0, center.x + 42.0, true);
    let (y0, y1) = canvas.clip_axis(center.y - 22.0, center.y + 22.0, false);
    for y in y0..y1 {
        for x in x0..x1 {
            let pos = [
                f64::from(x) + 0.5 - center.x,
                (f64::from(y) + 0.5 - center.y) * 2.38,
            ];
            let r = (pos[0] * pos[0] + pos[1] * pos[1]).sqrt() as f32;
            if r > 42.0 {
                continue;
            }
            let wave = (clock * 0.75).fract();
            let ripple = (1.0 - wave) * (-(r - 10.0 - wave * 25.0).abs() * 0.78).exp();
            let meniscus = (-(r - 15.0).abs() * 0.52).exp();
            let mut c = scale_lin(
                [0.94, 0.009, 0.031],
                0.26 + 0.66 * smoothstep(-13.0, 13.0, pos[0] as f32),
            );
            c = add_lin(c, scale_lin([1.0, 0.39, 0.25], meniscus + 0.6 * ripple));
            let alpha = ((1.0 - smoothstep(5.0, 15.0, r)) * 0.35).max(meniscus.max(ripple)) * 0.95;
            if alpha > 0.01 {
                canvas.blend(x, y, lin_col(c), alpha);
            }
        }
    }
}

/// The 3D stream: one tapered ribbon per segment between
/// consecutive layer anchors (flow shader stream mode is one
/// quad per segment), flared at both contacts of every
/// segment, narrow mid-flight — with side shading, travelling
/// cells, a gloss stripe and a soft glow. `clock` is seconds
/// on the 8-second flow clock; the shot passes FROZEN_CLOCK.
fn paint_stream(canvas: &mut Canvas, anchors: &[Point], clock: f32) {
    for (segment, pair) in anchors.windows(2).enumerate() {
        paint_stream_segment(canvas, pair[0], pair[1], segment, clock);
    }
    for anchor in anchors {
        paint_funnel(canvas, *anchor, clock);
    }
}

fn paint_stream_segment(canvas: &mut Canvas, from: Point, to: Point, segment: usize, clock: f32) {
    let path = vein_path(&[from, to]);
    // Cumulative arc length for the along-stream parameter.
    let mut cumulative = vec![0.0f64; path.len()];
    for i in 1..path.len() {
        cumulative[i] = cumulative[i - 1]
            + ((path[i].x - path[i - 1].x).powi(2) + (path[i].y - path[i - 1].y).powi(2)).sqrt();
    }
    let total = cumulative[path.len() - 1].max(1.0);
    let min_x = path.iter().map(|p| p.x).fold(f64::INFINITY, f64::min) - 46.0;
    let max_x = path.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max) + 46.0;
    let min_y = path.iter().map(|p| p.y).fold(f64::INFINITY, f64::min) - 46.0;
    let max_y = path.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max) + 46.0;
    let (x0, x1) = canvas.clip_axis(min_x, max_x, true);
    let (y0, y1) = canvas.clip_axis(min_y, max_y, false);
    for y in y0..y1 {
        for x in x0..x1 {
            let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
            // Nearest point on the centreline, with signed side.
            let (mut dist, mut signed, mut along) = (f64::INFINITY, 0.0, 0.0);
            for i in 0..path.len() - 1 {
                let (a, b) = (path[i], path[i + 1]);
                let (dx, dy) = (b.x - a.x, b.y - a.y);
                let len_sq = (dx * dx + dy * dy).max(f64::EPSILON);
                let t = (((px - a.x) * dx + (py - a.y) * dy) / len_sq).clamp(0.0, 1.0);
                let (qx, qy) = (a.x + dx * t, a.y + dy * t);
                let d = ((px - qx).powi(2) + (py - qy).powi(2)).sqrt();
                if d < dist {
                    dist = d;
                    let len = len_sq.sqrt();
                    signed = (dx * (py - qy) - dy * (px - qx)) / len;
                    along = (cumulative[i] + t * len) / total;
                }
            }
            // Width profile per segment: both contacts flare,
            // the middle narrows (shader stream mode, with
            // `along` as its `y` and the segment index as the
            // travel offset).
            let along = along as f32;
            let travel = along + segment as f32;
            let phase = (clock * 0.5 - segment as f32 * 0.5).fract() * 2.0;
            let beat = (-26.0 * (along - phase).powi(2)).exp();
            let wave = (6.28 * travel - 1.57 * clock).sin();
            let bend = (std::f32::consts::PI * along).sin();
            let drift = bend * (8.0 * wave + 4.0 * (along * std::f32::consts::PI + 2.35619 * clock).sin());
            let half = (7.5 + 1.6 * wave + 10.0 * (1.0 - bend).max(0.0).powi(6) + 3.0 * beat).max(1.0);
            let signed = signed as f32 - drift;
            let edge = signed.abs() - half;
            let _ = dist;
            let body = 1.0 - smoothstep(-0.4, 0.55, edge);
            let glow = (-edge.max(0.0) * 0.13).exp();
            let alpha = body.max(glow * 0.42);
            if alpha < 0.01 {
                continue;
            }
            let side = (signed / half).clamp(-1.0, 1.0);
            let mut wine = mix_lin(
                [0.12, 0.0005, 0.007],
                [0.73, 0.003, 0.022],
                smoothstep(-0.9, 0.89, side),
            );
            let grain = (31.0 * travel - 6.283185 * clock + (8.0 * side + 5.0 * travel).sin()).sin();
            wine = scale_lin(wine, 0.78 + 0.15 * grain + 0.36 * beat);
            // Two speeds of cells under the surface.
            for j in 0..2 {
                let row = travel * 9.0 - clock * if j == 0 { 4.5 } else { 3.25 };
                let seed = row.floor() * 4.11 + j as f32 * 2.1;
                let center_side =
                    0.32 * (seed + travel * 4.0).sin() + if j == 0 { -0.19 } else { 0.21 };
                let b = [
                    signed - half * center_side,
                    (row.fract() - 0.5) * (total as f32 / 9.0),
                ];
                let a = clock * 1.570796 + seed;
                let spun = [
                    b[0] * a.cos() - b[1] * a.sin(),
                    (b[0] * a.sin() + b[1] * a.cos()) * (1.33 + 0.45 * (seed + travel * 5.0).sin()),
                ];
                let r = (spun[0] * spun[0] + spun[1] * spun[1]).sqrt() / (3.75 + 1.1 * seed.sin());
                let ring = (-16.0 * (r - 0.69).powi(2)).exp();
                let mut cell = scale_lin([0.94, 0.009, 0.031], 0.12 + 0.78 * ring);
                cell = add_lin(
                    cell,
                    scale_lin(
                        [1.0, 0.39, 0.25],
                        0.29 * ring * smoothstep(0.4, 2.0, -spun[1]),
                    ),
                );
                wine = mix_lin(wine, cell, (1.0 - smoothstep(0.79, 1.0, r)) * 0.82);
            }
            let gloss = (-(side + 0.69 + 0.07 * wave).abs() * 16.0).exp()
                * (0.41 + 0.27 * wave + 0.2 * beat);
            wine = add_lin(wine, scale_lin([1.0, 0.46, 0.31], gloss));
            wine = add_lin(
                wine,
                scale_lin([1.0, 0.39, 0.25], 0.54 * (-edge.abs() * 1.8).exp()),
            );
            let c = mix_lin(scale_lin([0.94, 0.009, 0.031], 0.68), wine, body);
            canvas.blend(x, y, lin_col(c), alpha);
        }
    }
}

/// Paint the 3D cutaway into `map`: up to three detail layers
/// along the heaviest bloat branch, red branch region, dark grey
/// rest, stream ribbon between layer anchors, LEVEL gutter
/// labels and dark label chips (painted over the stream).
fn shot_3d(canvas: &mut Canvas, disk: &Disk, map: Rect) {
    let mut chain: Vec<&Node> = vec![&disk.root];
    while chain.len() < 3 {
        let next = chain
            .last()
            .unwrap()
            .children
            .iter()
            .filter(|child| child.bytes > 0)
            .max_by_key(|child| child.bloat_bytes());
        match next {
            Some(child) => chain.push(child),
            None => break,
        }
    }
    let layers = chain.len();
    let full = Rect::new(0.0, 0.0, map.w, map.h);
    let mut anchors: Vec<Point> = Vec::new();
    // Branch rect per finished layer, for the anchor-chain
    // projection of the next layer.
    let mut anchor_rects: Vec<Rect> = Vec::new();
    // Chips are collected and painted after the stream, as
    // upstream.
    struct Chip {
        title: String,
        bytes: u64,
        center: Point,
        w: f64,
        h: f64,
        is_branch: bool,
        anchor: Option<Point>,
    }
    let mut chips: Vec<Chip> = Vec::new();
    for (layer, node) in chain.iter().enumerate() {
        let projection =
            layer_projection_anchored(full, layer, layers, 1.0, DEFAULT_TURN, &anchor_rects);
        let cells = layout_frames(node, full, FrameOptions::detail());
        // Branch region: next layer's root, or on the top layer
        // the heaviest bloat cell (upstream traces the largest
        // cleanup folder; without this the top slab stays grey).
        let branch_owned;
        let branch = match chain.get(layer + 1) {
            Some(next) => Some(&next.path),
            None => {
                branch_owned = cells
                    .iter()
                    .filter(|cell| cell.depth == 0 && cell.bloat_bytes > 0)
                    .max_by_key(|cell| cell.bloat_bytes)
                    .map(|cell| cell.path.clone());
                branch_owned.as_ref()
            }
        };
        let mut anchor: Option<Point> = None;
        let mut fallback_anchor: Option<Point> = None;
        let mut branch_rect: Option<Rect> = None;
        // Active set, upstream `cutaway`: `red` updates only on
        // depth-0 cells, so active is exactly the branch top
        // and its descendants in paint order — not every item,
        // not ancestors of the branch.
        let mut current_top: Option<&std::path::Path> = None;
        for cell in &cells {
            if cell.depth == 0 {
                current_top = Some(&cell.path);
                if branch.is_some_and(|path| cell.path == *path) {
                    branch_rect = Some(cell.rect);
                }
            }
            let on_branch = branch.is_some_and(|path| current_top == Some(path.as_path()));
            let corners = projection.project_rect(full, cell.rect);
            let corners: [Point; 4] = corners.map(|p| Point::new(map.x + p.x, map.y + p.y));
            let projected_h = cell.rect.h / full.h.max(1.0) * projection.at.h;
            let thickness = slab_thickness(cell.depth, projection.lift, projected_h);
            let faces = slab_faces(corners, thickness, projection.skew);
            // Side faces (flow shader): active mixes toward
            // red, inactive is flat dark; both catch light at
            // the sweep's far edge.
            let side_base = if on_branch {
                lin_col(mix_lin([0.13, 0.001, 0.012], [0.94, 0.009, 0.031], 0.43))
            } else {
                lin_col([0.067, 0.029, 0.045])
            };
            canvas.fill_polygon(
                &faces.side_b,
                scale_col(side_base, face_shade(FaceKind::SideB)),
                1.0,
            );
            canvas.fill_polygon(
                &faces.side_a,
                scale_col(side_base, face_shade(FaceKind::SideA)),
                1.0,
            );
            // Light catching the slab's lower side edges.
            let edge_color = if on_branch {
                hex_col(0xff6a55)
            } else {
                hex_col(BONE_HEX)
            };
            let edge_alpha = if on_branch { 0.55 } else { 0.20 };
            canvas.stroke_segment(
                faces.side_a[0],
                faces.side_a[1],
                1.3,
                edge_color,
                edge_alpha,
            );
            canvas.stroke_segment(
                faces.side_b[0],
                faces.side_b[1],
                1.3,
                edge_color,
                edge_alpha,
            );
            // Roof: horizontal wavy vein bands (flow shader roof),
            // not the flat map's marble web.
            let seed = seed_of(&cell.path.to_string_lossy());
            let seed_bits = (seed % 32) as f32;
            let min_x = faces.roof.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
            let max_x = faces
                .roof
                .iter()
                .map(|p| p.x)
                .fold(f64::NEG_INFINITY, f64::max);
            let min_y = faces.roof.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
            let max_y = faces
                .roof
                .iter()
                .map(|p| p.y)
                .fold(f64::NEG_INFINITY, f64::max);
            let (rx0, rx1) = canvas.clip_axis(min_x, max_x, true);
            let (ry0, ry1) = canvas.clip_axis(min_y, max_y, false);
            let center = Point::new((min_x + max_x) / 2.0, (min_y + max_y) / 2.0);
            let dim = [
                ((max_x - min_x) / 2.0) as f32,
                ((max_y - min_y) / 2.0) as f32,
            ];
            for y in ry0..ry1 {
                for x in rx0..rx1 {
                    let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                    if !point_in_polygon(&faces.roof, px, py) {
                        continue;
                    }
                    // Flow-shader roof in local coordinates.
                    let lx = (px - center.x) as f32;
                    let ly = (py - center.y) as f32;
                    let tone = 0.57 + 0.38 * (seed_bits * 2.35).cos();
                    let swirl = (lx * 0.025
                        + (ly * 0.07 + FROZEN_CLOCK * 1.57).sin()
                        + FROZEN_CLOCK * 1.57
                        + seed_bits)
                        .sin();
                    let vein = (ly * 0.27
                        + swirl * 2.7
                        + (lx * 0.08 - FROZEN_CLOCK * 1.57).sin())
                    .sin();
                    let mut c = scale_lin([0.052, 0.031, 0.047], tone + 0.12 * swirl);
                    if on_branch {
                        c = add_lin(
                            scale_lin(
                                [0.94, 0.009, 0.031],
                                (tone * 0.62 + 0.105 * swirl + 0.072 * vein).max(0.025),
                            ),
                            [0.052, 0.001, 0.01],
                        );
                    }
                    let dist = (lx.abs() - dim[0]).max(ly.abs() - dim[1]);
                    let edge_color = if on_branch {
                        [1.0, 0.39, 0.25]
                    } else {
                        [0.15, 0.077, 0.082]
                    };
                    c = add_lin(c, scale_lin(edge_color, (-dist.abs() * 1.5).exp()));
                    canvas.blend(x, y, lin_col(c), 1.0);
                }
            }
            let mut rim = faces.roof.to_vec();
            rim.push(faces.roof[0]);
            canvas.stroke_polyline(
                &rim,
                1.1,
                hex_col(if on_branch { 0xff8a7a } else { BONE_HEX }),
                if on_branch { 0.38 } else { 0.16 },
            );
            if cell.depth == 0 && on_branch {
                let center = projection.project(
                    full,
                    cell.rect.x + cell.rect.w / 2.0,
                    cell.rect.y + cell.rect.h / 2.0,
                );
                let center = Point::new(map.x + center.x, map.y + center.y);
                if fallback_anchor.is_none() {
                    fallback_anchor = Some(center);
                }
                if branch.is_some_and(|path| cell.path == *path) && anchor.is_none() {
                    anchor = Some(center);
                }
            }
        }
        let anchor = anchor.or(fallback_anchor);
        if let Some(anchor) = anchor {
            anchors.push(anchor);
        }
        if let Some(rect) = branch_rect {
            anchor_rects.push(rect);
        }
        // LEVEL gutter label.
        let target = layer_target(full, layer, layers);
        let label_y = map.y + target.y + target.h / 2.0 - 30.0;
        draw_text(
            canvas,
            map.x + 4.0,
            label_y,
            10.5,
            hex_col(0xff7782),
            1.0,
            Face::SansSemiBold,
            &format!("LEVEL 0{}", layer + 1),
        );
        draw_text(
            canvas,
            map.x + 4.0,
            label_y + 18.0,
            14.0,
            hex_col(BONE_HEX),
            1.0,
            Face::SansSemiBold,
            &truncate_chars(&node.name, 14),
        );
        draw_text(
            canvas,
            map.x + 4.0,
            label_y + 39.0,
            12.0,
            hex_col(0xcaa7ac),
            1.0,
            Face::SansMedium,
            &size_text(node.bytes),
        );
        for cell in cells.iter().filter(|cell| cell.depth == 0) {
            let projected_w = cell.rect.w / full.w * target.w;
            let projected_h = cell.rect.h / full.h * target.h;
            if projected_w < 66.0 || projected_h < 24.0 {
                continue;
            }
            let center = projection.project(
                full,
                cell.rect.x + cell.rect.w / 2.0,
                cell.rect.y + cell.rect.h / 2.0,
            );
            chips.push(Chip {
                title: cell.title.clone(),
                bytes: cell.bytes,
                center: Point::new(map.x + center.x, map.y + center.y),
                w: projected_w,
                h: projected_h,
                is_branch: branch.is_some_and(|path| cell.path == *path),
                anchor,
            });
        }
    }
    paint_stream(canvas, &anchors, FROZEN_CLOCK);
    // Label chips, upstream placement: a wide branch chip sits
    // beside the stream anchor, a narrow one below it; chips
    // stay inside their cell's projected bounds.
    for Chip {
        title,
        bytes,
        center,
        w,
        h,
        is_branch,
        anchor,
    } in chips
    {
        let wide = is_branch && w > 215.0;
        let chip_w = (if wide { w * 0.5 - 24.0 } else { w - 12.0 }).min(155.0);
        if chip_w < 40.0 {
            continue;
        }
        let tall = h > 49.0;
        let chip_h = if tall { 43.0 } else { 22.0 };
        let (cx, mut cy) = (center.x, center.y);
        let mut chip_x = cx - chip_w * 0.5;
        if let Some(anchor) = anchor
            && (anchor.x - cx).abs() < chip_w * 0.5 + 15.0
            && (anchor.y - cy).abs() < chip_h * 0.5 + 8.0
        {
            if wide {
                chip_x = if anchor.x <= cx {
                    cx + 22.0
                } else {
                    cx - chip_w - 22.0
                };
            } else if is_branch {
                cy += chip_h * 0.5 + 12.0;
            }
        }
        chip_x = clamp_range(chip_x, cx - w * 0.5, cx + w * 0.5 - chip_w);
        let chip = Rect::new(chip_x, cy - chip_h * 0.5, chip_w, chip_h);
        canvas.rounded_rect(
            chip,
            5.0,
            hex_col(if is_branch { 0x28030b } else { BG_HEX }),
            0.91,
        );
        let name_size = if tall { 14.0 } else { 11.0 };
        draw_text(
            canvas,
            chip.x + 7.0,
            chip.y + 3.0,
            name_size,
            hex_col(BONE_HEX),
            1.0,
            Face::SansSemiBold,
            &crate::fonts::fit(Face::SansSemiBold, &title, name_size, chip_w - 14.0),
        );
        if tall {
            draw_text(
                canvas,
                chip.x + 7.0,
                chip.y + 23.0,
                12.0,
                hex_col(0xffc9c4),
                1.0,
                Face::SansMedium,
                &size_text(bytes),
            );
        }
    }
}

/// The full-window shot. `three_d` selects the cutaway map and
/// the largest-files sidebar list; otherwise the flat map and
/// the bulk-cleanup checklist. Returns RGBA pixels.
pub fn render_shot(disk: &Disk, three_d: bool, now: u64, scan_seconds: f64) -> (u32, u32, Vec<u8>) {
    let mut canvas = Canvas::new(SHOT_WIDTH, SHOT_HEIGHT, hex_col(BG_HEX));
    let bone = hex_col(BONE_HEX);
    // Layout: pad 16, panel 340, top 100, foot 40 (upstream).
    let map = Rect::new(16.0, 100.0, 1084.0, 760.0);
    let inner_x = 1122.0;
    let inner_w = 296.0;
    let filter = Filter::default();
    let matched = filter.matched_items(&disk.items, &disk.root.path, &disk.root.path, now);
    let matched_bytes: u64 = matched.iter().map(|item| item.bytes).sum();
    let sums = filter.category_sums(&disk.items, &disk.root.path, &disk.root.path, now);

    // Header: drop logo, serif wordmark, breadcrumb, view pills.
    paint_drop(&mut canvas, Rect::new(16.0, 10.0, 30.0, 34.0), None, FROZEN_CLOCK);
    draw_text(
        &mut canvas,
        54.0,
        10.0,
        32.0,
        bone,
        1.0,
        Face::Serif,
        "Leech",
    );
    draw_text(
        &mut canvas,
        196.0,
        19.0,
        15.0,
        bone,
        0.95,
        Face::SansSemiBold,
        &truncate_chars(&disk.root.name, 28),
    );
    let pills_x = map.x + map.w - (52.0 + 4.0 + 60.0 + 4.0 + 72.0);
    pill(
        &mut canvas,
        Rect::new(pills_x, 13.0, 52.0, 26.0),
        "Flat",
        !three_d,
    );
    pill(
        &mut canvas,
        Rect::new(pills_x + 56.0, 13.0, 60.0, 26.0),
        "3D",
        three_d,
    );
    pill(
        &mut canvas,
        Rect::new(pills_x + 120.0, 13.0, 72.0, 26.0),
        "Rescan",
        false,
    );
    // Search pill and All files / Matches only.
    let search = Rect::new(16.0, 60.0, 372.0, 32.0);
    canvas.rounded_rect(search, 8.0, hex_col(SOLID_HEX), 1.0);
    canvas.stroke_rounded_rect(search, 8.0, hex_col(SEARCH_BORDER_HEX), 1.0);
    draw_text(
        &mut canvas,
        27.0,
        69.5,
        13.0,
        bone,
        0.64,
        Face::Sans,
        "Search cleanup paths or categories",
    );
    let layout_box = Rect::new(map.x + map.w - 190.0, 60.0, 190.0, 32.0);
    canvas.rounded_rect(layout_box, 8.0, hex_col(SOLID_HEX), 1.0);
    pill(
        &mut canvas,
        Rect::new(layout_box.x + 3.0, 63.0, 80.0, 26.0),
        "All files",
        true,
    );
    pill(
        &mut canvas,
        Rect::new(layout_box.x + 83.0, 63.0, 104.0, 26.0),
        "Matches only",
        false,
    );

    if three_d {
        shot_3d(&mut canvas, disk, map);
    } else {
        shot_tiles(&mut canvas, disk, map, now);
    }

    // Footer.
    if three_d {
        let mut x = 16.0;
        for (label, selected) in [
            ("Replay path", false),
            ("Pause", false),
            ("File detail", true),
            ("1 GB+", false),
        ] {
            let width = text_width(Face::SansSemiBold, label, 12.0) + 24.0;
            pill(
                &mut canvas,
                Rect::new(x, 867.0, width, 26.0),
                label,
                selected,
            );
            x += width + 8.0;
        }
        draw_text(
            &mut canvas,
            470.0,
            874.0,
            12.0,
            hex_col(0xcaa7ac),
            1.0,
            Face::SansMedium,
            "Drag to turn  ·  Click to open  ·  Compare sizes within each layer",
        );
    } else {
        draw_text(
            &mut canvas,
            16.0,
            874.0,
            12.0,
            bone,
            0.60,
            Face::Sans,
            "Red is what your tools can build or download again.",
        );
        draw_text_right(
            &mut canvas,
            map.x + map.w,
            874.0,
            12.0,
            bone,
            0.86,
            Face::SansMedium,
            &format!(
                "{} files in {:.1} s",
                count_text(disk.files),
                scan_seconds.max(0.0)
            ),
        );
    }

    // Sidebar summary: lead, serif total, drop gauge, tube.
    let unit = if matched.len() == 1 {
        "folder"
    } else {
        "folders"
    };
    draw_text(
        &mut canvas,
        inner_x,
        22.0,
        13.0,
        bone,
        0.72,
        Face::SansMedium,
        &format!("{} {} to review", count_text(matched.len() as u64), unit),
    );
    let total_size = if matched_bytes >= 100_000_000_000 {
        36.0
    } else {
        41.0
    };
    draw_text(
        &mut canvas,
        inner_x,
        42.0,
        total_size,
        bone,
        1.0,
        Face::Serif,
        &size_text(matched_bytes),
    );
    let share = if disk.root.bytes > 0 {
        matched_bytes as f64 / disk.root.bytes as f64
    } else {
        0.0
    };
    paint_drop(
        &mut canvas,
        Rect::new(inner_x + inner_w - 88.0, 18.0, 88.0, 101.0),
        Some(share),
        FROZEN_CLOCK,
    );
    let tube = Rect::new(inner_x, 128.0, inner_w, 12.0);
    canvas.rounded_rect(tube, 6.0, hex_col(SOLID_HEX), 1.0);
    let total = disk.root.bytes.max(1) as f64;
    let keep_w = inner_w * ((disk.root.bytes - matched_bytes.min(disk.root.bytes)) as f64 / total);
    let red_w = inner_w * (matched_bytes.min(disk.root.bytes) as f64 / total);
    // Square segments clipped by the tube radius (no rounded notch
    // at the junction): paint per-pixel inside the tube outline.
    for px in inner_x as i32..(inner_x + inner_w).ceil() as i32 {
        for py in 128..140 {
            let lx = f64::from(px) + 0.5 - inner_x;
            let ly = f64::from(py) + 0.5 - 128.0;
            let cx = lx.min(inner_w - lx);
            let cy = ly.min(12.0 - ly);
            if cx < 6.0 && cy < 6.0 {
                let dx = 6.0 - cx;
                let dy = 6.0 - cy;
                if dx * dx + dy * dy > 36.0 {
                    continue;
                }
            }
            let color = if lx < keep_w {
                hex_col(TUBE_KEEP_HEX)
            } else {
                hex_col(TUBE_RED_HEX)
            };
            canvas.blend(px, py, color, 1.0);
        }
    }
    let _ = red_w;
    canvas.stroke_rounded_rect(tube, 6.0, hex_col(TUBE_BORDER_HEX), 1.0);
    draw_text(
        &mut canvas,
        inner_x,
        148.0,
        12.5,
        bone,
        0.62,
        Face::Sans,
        &format!("{} in {}", size_text(disk.root.bytes), disk.root.name),
    );
    let half = (inner_w - 5.0) / 2.0;
    pill(
        &mut canvas,
        Rect::new(inner_x, 172.0, half, 28.0),
        "Cleanup",
        true,
    );
    pill(
        &mut canvas,
        Rect::new(inner_x + half + 5.0, 172.0, half, 28.0),
        &format!("Worktrees  {}", count_text(disk.linked_worktrees)),
        false,
    );
    draw_text(
        &mut canvas,
        inner_x,
        212.0,
        12.0,
        bone,
        0.82,
        Face::SansSemiBold,
        "Minimum size",
    );
    segmented(&mut canvas, inner_x, 232.0, inner_w, &SIZE_LABELS, 0);
    draw_text(
        &mut canvas,
        inner_x,
        278.0,
        12.0,
        bone,
        0.82,
        Face::SansSemiBold,
        "Unchanged for at least",
    );
    segmented(&mut canvas, inner_x, 298.0, inner_w, &AGE_LABELS, 0);

    // Categories: red-gradient proportion bars.
    draw_text(
        &mut canvas,
        inner_x,
        344.0,
        12.0,
        bone,
        0.84,
        Face::SansSemiBold,
        "Categories",
    );
    draw_text_right(
        &mut canvas,
        inner_x + inner_w,
        344.0,
        11.5,
        bone,
        0.60,
        Face::SansMedium,
        "Select one or more",
    );
    let mut kinds: Vec<(Kind, u64, u64)> = super::classify::KINDS
        .iter()
        .map(|kind| (*kind, sums[kind.index()].0, sums[kind.index()].1))
        .filter(|(_, bytes, _)| *bytes > 0)
        .collect();
    kinds.sort_by_key(|(_, bytes, _)| Reverse(*bytes));
    let most = kinds
        .first()
        .map(|(_, bytes, _)| *bytes)
        .unwrap_or(1)
        .max(1);
    for (index, (kind, bytes, count)) in kinds.iter().take(6).enumerate() {
        let y = 368.0 + index as f64 * 33.0;
        let row = Rect::new(inner_x, y, inner_w, 29.0);
        canvas.rounded_rect(row, 7.0, hex_col(SOLID_HEX), 1.0);
        let bar_w = (inner_w * (*bytes as f64 / most as f64)).max(3.0);
        // Liquid bar (vessel shader, bar mode): level 0.84 under
        // a bright face band, swinging curved end with lip
        // light, text band darkened, caustics near the surface.
        // Category mark seed bits are the kind index.
        let seed_bits = kind.index() as f32;
        let bar_vessel = Vessel::with_level(bar_w, 29.0, 0.84);
        let bar_turn = FROZEN_CLOCK / 8.0;
        let bar_wave = [
            0.8 * (f64::from(seed_bits) + 2.0 * std::f64::consts::PI * f64::from(bar_turn) * 2.0).sin(),
            0.9 * (f64::from(seed_bits) + 2.0 * std::f64::consts::PI * f64::from(bar_turn) * 3.0).cos(),
            0.54,
        ];
        let swing = (bar_w.min(inner_w - bar_w) * 0.14).clamp(0.0, 1.0);
        for px in inner_x as i32..(inner_x + inner_w).ceil() as i32 {
            for py in y as i32..(y + 29.0).ceil() as i32 {
                let lx = f64::from(px) + 0.5 - inner_x;
                let ly = f64::from(py) + 0.5 - y;
                if rrect_sdf(f64::from(px) + 0.5, f64::from(py) + 0.5, row, 7.0) > 0.0 {
                    continue;
                }
                let down = (ly / 29.0) as f32;
                // Bar curve at rest (stir 0): 0.6*cos(2pi*down).
                let curve = 0.6 * (std::f32::consts::TAU * down).cos();
                let right = bar_w - lx + swing * f64::from(curve);
                let limit = smoothstep(-0.7, 0.7, right as f32);
                if limit <= 0.0 {
                    continue;
                }
                let lip_light = swing as f32 * (-right.abs() as f32 * 1.3).exp();
                // Surface at level 0.84 with the bar wave;
                // face band between back and front edges.
                let (front, back) = bar_vessel.surface_at(
                    lx,
                    bar_w,
                    29.0,
                    bar_wave,
                    0.0,
                    f64::from(seed_bits),
                    f64::from(bar_turn),
                    0.5,
                );
                let mut c = if ly >= front {
                    let sunk = (ly - front.max(0.0)).max(0.0) as f32;
                    // Reach clamps to 40 at this height.
                    let reach = 40.0f32;
                    let mut blood = mix_lin(
                        [0.86, 0.018, 0.030],
                        [0.42, 0.0040, 0.014],
                        smoothstep(0.0, reach * 0.42, sunk),
                    );
                    blood = mix_lin(
                        blood,
                        [0.050, 0.0009, 0.0042],
                        smoothstep(reach * 0.22, reach, sunk),
                    );
                    // Caustic ridge, same field as the vessel.
                    let fine = fine_factor(29.0);
                    let turn = FROZEN_CLOCK / 8.0;
                    let drift = (std::f32::consts::TAU * turn).sin() * 0.9;
                    let gx = lx as f32 * 0.030 + seed_bits;
                    let gy = sunk * 0.030 + seed_bits;
                    let cos_turn = (std::f32::consts::TAU * turn).cos();
                    let n1 = gradient_noise(gx + drift, gy * 1.7 + cos_turn * 0.6);
                    let (tx, ty) = turned(gx, gy);
                    let n2 = gradient_noise(tx * 2.1 - cos_turn * 0.8, ty * 2.1 + drift);
                    let ridge = (1.0 - (n1 + n2 - 1.0).abs() * 2.6).clamp(0.0, 1.0);
                    blood = add_lin(
                        blood,
                        scale_lin(
                            [0.60, 0.040, 0.035],
                            fine * ridge.powi(3) * (-sunk / (reach * 0.20)).exp() * 0.62,
                        ),
                    );
                    let glow = skin_glow_fine(sunk, fine);
                    blood = add_lin(blood, [glow.r, glow.g, glow.b]);
                    blood
                } else if ly >= back {
                    let across = ((ly - back) / (front - back).max(0.5)) as f32;
                    mix_lin([0.36, 0.016, 0.020], [1.0, 0.215, 0.150], across)
                } else {
                    [0.0205, 0.0150, 0.0160]
                };
                let text_band = smoothstep(0.16, 0.34, down) * (1.0 - smoothstep(0.72, 0.98, down));
                c = scale_lin(c, 1.0 - 0.54 * text_band);
                let highlight = 0.55
                    + 0.35 * (std::f32::consts::TAU * (down + (FROZEN_CLOCK / 8.0) * 2.0)).cos();
                c = add_lin(c, scale_lin([0.94, 0.19, 0.12], lip_light * highlight));
                canvas.blend(px, py, lin_col(c), limit);
            }
        }
        draw_text(
            &mut canvas,
            inner_x + 10.0,
            y + 8.0,
            13.0,
            bone,
            0.96,
            Face::SansMedium,
            kind.label(),
        );
        draw_text(
            &mut canvas,
            inner_x + 10.0 + text_width(Face::SansMedium, kind.label(), 13.0) + 7.0,
            y + 9.0,
            11.0,
            bone,
            0.70,
            Face::Sans,
            &count_text(*count),
        );
        draw_text_right(
            &mut canvas,
            inner_x + inner_w - 10.0,
            y + 8.0,
            13.0,
            bone,
            0.96,
            Face::SansMedium,
            &size_text(*bytes),
        );
    }
    if kinds.len() > 6 {
        draw_text(
            &mut canvas,
            inner_x,
            368.0 + 6.0 * 33.0,
            11.5,
            bone,
            0.64,
            Face::Sans,
            &format!("Scroll for all {} categories", kinds.len()),
        );
    }

    // Bottom list: checklist (flat) or largest files (3D).
    if three_d {
        draw_text(
            &mut canvas,
            inner_x,
            648.0,
            13.0,
            bone,
            0.94,
            Face::SansSemiBold,
            "Largest files",
        );
        pill(
            &mut canvas,
            Rect::new(inner_x + inner_w - 110.0, 644.0, 110.0, 24.0),
            "Review folders",
            false,
        );
        let mut files = Vec::new();
        collect_files(&disk.root, &mut files);
        files.sort_by_key(|(_, bytes)| Reverse(*bytes));
        let largest = files.first().map(|(_, bytes)| *bytes).unwrap_or(1).max(1);
        for (index, (name, bytes)) in files.iter().take(5).enumerate() {
            let y = 680.0 + index as f64 * 36.0;
            canvas.rounded_rect(
                Rect::new(inner_x, y, inner_w, 35.0),
                5.0,
                hex_col(SOLID_HEX),
                0.85,
            );
            draw_text(
                &mut canvas,
                inner_x + 8.0,
                y + 6.0,
                13.0,
                bone,
                0.96,
                Face::SansMedium,
                &truncate_chars(name, 24),
            );
            draw_text_right(
                &mut canvas,
                inner_x + inner_w - 8.0,
                y + 6.0,
                12.0,
                bone,
                0.86,
                Face::SansMedium,
                &size_text(*bytes),
            );
            let ratio = *bytes as f64 / largest as f64;
            canvas.rounded_rect(
                Rect::new(inner_x + 7.0, y + 29.0, (inner_w - 14.0) * ratio, 2.0),
                1.0,
                hex_col(0x915b62),
                1.0,
            );
        }
    } else {
        draw_text(
            &mut canvas,
            inner_x,
            648.0,
            12.0,
            bone,
            0.80,
            Face::SansMedium,
            "Check folders for bulk cleanup",
        );
        pill(
            &mut canvas,
            Rect::new(inner_x, 672.0, 102.0, 25.0),
            "Largest first ↓",
            false,
        );
        let shown = matched.len().min(3);
        if !matched.is_empty() {
            draw_text_right(
                &mut canvas,
                inner_x + inner_w,
                678.0,
                11.5,
                bone,
                0.65,
                Face::SansMedium,
                &format!("1–{} of {}", shown, count_text(matched.len() as u64)),
            );
        }
        for (index, item) in matched.iter().take(3).enumerate() {
            let y = 706.0 + index as f64 * 36.0;
            canvas.rounded_rect(
                Rect::new(inner_x, y + 4.0, 20.0, 20.0),
                5.0,
                hex_col(SOLID_HEX),
                1.0,
            );
            canvas.stroke_rounded_rect(
                Rect::new(inner_x, y + 4.0, 20.0, 20.0),
                5.0,
                hex_col(0x726065),
                1.0,
            );
            draw_text(
                &mut canvas,
                inner_x + 28.0,
                y,
                12.5,
                bone,
                0.96,
                Face::SansMedium,
                &truncate_chars(&item_title(item, &disk.root.path), 26),
            );
            draw_text(
                &mut canvas,
                inner_x + 28.0,
                y + 16.0,
                11.0,
                bone,
                0.64,
                Face::Sans,
                &format!(
                    "{}  ·  {}",
                    item.kind.label(),
                    age_text(now.saturating_sub(item.newest) / 86_400)
                ),
            );
            draw_text_right(
                &mut canvas,
                inner_x + inner_w,
                y + 4.0,
                12.5,
                bone,
                0.72,
                Face::SansMedium,
                &size_text(item.bytes),
            );
        }
    }
    (SHOT_WIDTH, SHOT_HEIGHT, canvas.pixels)
}

/// `--shot` modes: flat/3D window, review screen, updates panel,
/// menu-bar panel (upstream reference sizes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShotMode {
    Flat,
    ThreeD,
    Review,
    Updates,
    MenuBar,
}

pub fn parse_shot_mode(arg: &str) -> ShotMode {
    match arg {
        "3d" | "three-d" => ShotMode::ThreeD,
        "review" => ShotMode::Review,
        "updates" => ShotMode::Updates,
        "menu-bar" | "menu" => ShotMode::MenuBar,
        _ => ShotMode::Flat,
    }
}

pub fn render_shot_mode(
    disk: &Disk,
    mode: ShotMode,
    now: u64,
    scan_seconds: f64,
) -> (u32, u32, Vec<u8>) {
    match mode {
        ShotMode::Flat => render_shot(disk, false, now, scan_seconds),
        ShotMode::ThreeD => render_shot(disk, true, now, scan_seconds),
        ShotMode::Review => render_shot_review(disk, now),
        ShotMode::Updates => render_shot_updates(),
        ShotMode::MenuBar => render_shot_menu(disk),
    }
}

fn wrap_text(face: Face, text: &str, size: f64, max_w: f64) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if text_width(face, &candidate, size) > max_w && !line.is_empty() {
                lines.push(line);
                line = word.to_string();
            } else {
                line = candidate;
            }
        }
        lines.push(line);
    }
    lines
}

/// Review cleanup screen at the reference 1200x750: map with
/// selected outlines + review panel (review.jpg / look.blood).
fn render_shot_review(disk: &Disk, now: u64) -> (u32, u32, Vec<u8>) {
    let mut canvas = Canvas::new(1200, 750, hex_col(BG_HEX));
    let bone = hex_col(BONE_HEX);
    paint_drop(&mut canvas, Rect::new(16.0, 10.0, 30.0, 34.0), None, FROZEN_CLOCK);
    draw_text(
        &mut canvas,
        54.0,
        10.0,
        32.0,
        bone,
        1.0,
        Face::Serif,
        "Leech",
    );
    draw_text(
        &mut canvas,
        196.0,
        19.0,
        15.0,
        bone,
        0.95,
        Face::SansSemiBold,
        &truncate_chars(&disk.root.name, 28),
    );
    let mut items: Vec<_> = disk
        .items
        .iter()
        .filter(|item| !item.inspect_only)
        .collect();
    items.sort_by_key(|item| Reverse(item.bytes));
    let chosen: Vec<_> = items.into_iter().take(2).collect();
    let selected: Vec<std::path::PathBuf> = chosen.iter().map(|item| item.path.clone()).collect();
    let map = Rect::new(16.0, 100.0, 844.0, 610.0);
    shot_tiles_selected(&mut canvas, disk, map, now, &selected);
    // Panel.
    let x = 882.0;
    let w = 296.0;
    draw_text(
        &mut canvas,
        x,
        108.0,
        21.0,
        bone,
        1.0,
        Face::SansSemiBold,
        "Review cleanup",
    );
    let total: u64 = chosen.iter().map(|item| item.bytes).sum();
    draw_text(
        &mut canvas,
        x,
        140.0,
        14.0,
        bone,
        0.84,
        Face::SansMedium,
        &format!("{} items · {}", chosen.len(), size_text(total)),
    );
    let mut y = 178.0;
    for item in &chosen {
        let name = item
            .path
            .strip_prefix(&disk.root.path)
            .unwrap_or(&item.path)
            .display()
            .to_string();
        draw_text(
            &mut canvas,
            x,
            y,
            13.0,
            bone,
            1.0,
            Face::SansSemiBold,
            &crate::fonts::fit(Face::SansSemiBold, &name, 13.0, w - 80.0),
        );
        draw_text_right(
            &mut canvas,
            x + w,
            y,
            13.0,
            bone,
            0.82,
            Face::Sans,
            &size_text(item.bytes),
        );
        draw_text(
            &mut canvas,
            x,
            y + 20.0,
            12.0,
            bone,
            0.70,
            Face::Sans,
            &crate::fonts::fit(Face::Sans, &item.path.display().to_string(), 12.0, w),
        );
        y += 56.0;
    }
    for (i, line) in wrap_text(
        Face::SansMedium,
        "Items move to the Trash. Nothing is deleted permanently.",
        12.0,
        w,
    )
    .iter()
    .enumerate()
    {
        draw_text(
            &mut canvas,
            x,
            y + 8.0 + i as f64 * 17.0,
            12.0,
            bone,
            0.80,
            Face::SansMedium,
            line,
        );
    }
    // Back + Move buttons at panel bottom.
    pill(&mut canvas, Rect::new(x, 692.0, 70.0, 34.0), "Back", false);
    let move_rect = Rect::new(x + 78.0, 692.0, w - 78.0, 34.0);
    canvas.rounded_rect(move_rect, 8.0, hex_col(FRESH_HEX), 1.0);
    let label = format!("Move {} items to Trash", chosen.len());
    draw_text(
        &mut canvas,
        move_rect.x + (move_rect.w - text_width(Face::SansSemiBold, &label, 13.0)) / 2.0,
        move_rect.y + 10.0,
        13.0,
        bone,
        1.0,
        Face::SansSemiBold,
        &label,
    );
    (1200, 750, canvas.pixels)
}

/// Updates panel 900x784 (450x392 logical at 2x, updates.png /
/// packaging/updates.m tokens), deterministic fixture release.
fn render_shot_updates() -> (u32, u32, Vec<u8>) {
    let scale = 2.0;
    let mut canvas = Canvas::new(900, 784, hex_col(0x201a1d));
    let bone = hex_col(BONE_HEX);
    let t = |canvas: &mut Canvas, x: f64, y: f64, size: f64, alpha: f32, face: Face, text: &str| {
        draw_text(
            canvas,
            x * scale,
            y * scale,
            size * scale,
            bone,
            alpha,
            face,
            text,
        );
    };
    paint_drop(&mut canvas, Rect::new(32.0, 32.0, 112.0, 112.0), None, FROZEN_CLOCK);
    t(
        &mut canvas,
        82.0,
        22.0,
        19.0,
        1.0,
        Face::SansSemiBold,
        "Leech 0.3.0 is available",
    );
    for (i, line) in wrap_text(
        Face::Sans,
        "You have Leech 0.2.1. Homebrew will update this copy of Leech.",
        13.0,
        346.0,
    )
    .iter()
    .enumerate()
    {
        t(
            &mut canvas,
            82.0,
            58.0 + i as f64 * 18.0,
            13.0,
            0.88,
            Face::Sans,
            line,
        );
    }
    // Notes box.
    canvas.rounded_rect(
        Rect::new(44.0, 220.0, 812.0, 310.0),
        12.0,
        hex_col(0x161013),
        1.0,
    );
    let notes = "Full 1:1 completion.\n\n- Menu bar helper and summary\n- Homebrew install update\n- Bengali folder names\n- Visual fidelity pass";
    let mut y = 118.0;
    for line in notes.lines() {
        t(&mut canvas, 32.0, y, 13.0, 0.90, Face::Sans, line);
        y += 19.0;
    }
    // Checkbox row.
    canvas.stroke_rounded_rect(Rect::new(44.0, 592.0, 28.0, 28.0), 6.0, bone, 0.7);
    t(
        &mut canvas,
        44.0,
        298.0,
        13.0,
        0.92,
        Face::Sans,
        "Automatically install updates when Leech is idle",
    );
    // Buttons: View on GitHub / Install Update (red) / Close.
    let by = 336.0;
    for (x, w, label, red) in [
        (22.0, 165.0, "View on GitHub", false),
        (195.0, 148.0, "Install Update", true),
        (351.0, 77.0, "Close", false),
    ] {
        let rect = Rect::new(x * scale, by * scale, w * scale, 68.0);
        canvas.rounded_rect(
            rect,
            16.0,
            hex_col(if red { FRESH_HEX } else { 0x44373c }),
            1.0,
        );
        let tw = text_width(Face::SansSemiBold, label, 26.0);
        draw_text(
            &mut canvas,
            rect.x + (rect.w - tw) / 2.0,
            rect.y + 20.0,
            26.0,
            bone,
            1.0,
            Face::SansSemiBold,
            label,
        );
    }
    (900, 784, canvas.pixels)
}

/// Menu-bar panel 692x688 (346x344 logical at 2x, menu-bar.png /
/// packaging/menu.m tokens) from the scanned disk summary.
fn render_shot_menu(disk: &Disk) -> (u32, u32, Vec<u8>) {
    let scale = 2.0;
    let mut canvas = Canvas::new(692, 688, hex_col(0x201a1d));
    let bone = hex_col(BONE_HEX);
    let (cleanup, trash) = super::menu_summary::menu_totals(disk);
    paint_drop(&mut canvas, Rect::new(30.0, 26.0, 64.0, 64.0), None, FROZEN_CLOCK);
    draw_text(
        &mut canvas,
        104.0,
        26.0,
        44.0,
        bone,
        1.0,
        Face::Serif,
        "Leech",
    );
    draw_text_right(
        &mut canvas,
        656.0,
        36.0,
        24.0,
        bone,
        0.75,
        Face::Sans,
        "This Mac",
    );
    draw_text(
        &mut canvas,
        36.0,
        108.0,
        66.0,
        bone,
        1.0,
        Face::SansSemiBold,
        &format!("{} free", size_text(disk.root.bytes)),
    );
    // Meter: cream free, burgundy used, bright cleanup at used end.
    let meter = Rect::new(36.0, 196.0, 620.0, 24.0);
    canvas.rounded_rect(meter, 12.0, hex_col(0xfff7f2), 1.0);
    let used_w = meter.w * 0.72;
    canvas.gradient_rect(
        Rect::new(meter.x, meter.y, used_w, 24.0),
        12.0,
        hex_col(0x571328),
        hex_col(0x9c354b),
        true,
        1.0,
    );
    let clean_w = (meter.w * 0.08).min(used_w);
    canvas.gradient_rect(
        Rect::new(meter.x + used_w - clean_w, meter.y, clean_w, 24.0),
        4.0,
        hex_col(0xef0730),
        hex_col(0xff6655),
        true,
        1.0,
    );
    draw_text(
        &mut canvas,
        36.0,
        234.0,
        26.0,
        hex_col(0xd4c9cc),
        1.0,
        Face::Sans,
        "Used of total",
    );
    canvas.rounded_rect(
        Rect::new(36.0, 300.0, 18.0, 18.0),
        9.0,
        hex_col(0xff5366),
        1.0,
    );
    draw_text(
        &mut canvas,
        72.0,
        290.0,
        30.0,
        bone,
        1.0,
        Face::SansSemiBold,
        "Cleanup estimate",
    );
    draw_text_right(
        &mut canvas,
        656.0,
        288.0,
        36.0,
        bone,
        1.0,
        Face::SansSemiBold,
        &size_text(cleanup),
    );
    draw_text(
        &mut canvas,
        36.0,
        336.0,
        24.0,
        bone,
        0.72,
        Face::Sans,
        "Scanned just now",
    );
    draw_text(
        &mut canvas,
        36.0,
        386.0,
        26.0,
        bone,
        0.88,
        Face::Sans,
        "Already in Trash",
    );
    draw_text_right(
        &mut canvas,
        656.0,
        386.0,
        26.0,
        bone,
        0.88,
        Face::Sans,
        &size_text(trash),
    );
    let _ = scale;
    // Scan now / Review buttons.
    canvas.rounded_rect(
        Rect::new(32.0, 512.0, 260.0, 72.0),
        16.0,
        hex_col(0x44373c),
        1.0,
    );
    draw_text(
        &mut canvas,
        92.0,
        534.0,
        26.0,
        bone,
        1.0,
        Face::SansSemiBold,
        "Scan now",
    );
    canvas.rounded_rect(
        Rect::new(302.0, 512.0, 358.0, 72.0),
        16.0,
        hex_col(0xbf193b),
        1.0,
    );
    draw_text(
        &mut canvas,
        356.0,
        534.0,
        26.0,
        bone,
        1.0,
        Face::SansSemiBold,
        "Review in Leech",
    );
    canvas.stroke_rounded_rect(Rect::new(36.0, 616.0, 28.0, 28.0), 6.0, bone, 0.7);
    draw_text(
        &mut canvas,
        80.0,
        618.0,
        26.0,
        bone,
        0.92,
        Face::Sans,
        "Start at login",
    );
    draw_text_right(
        &mut canvas,
        656.0,
        620.0,
        24.0,
        bone,
        0.8,
        Face::Sans,
        "Quit menu bar",
    );
    (692, 688, canvas.pixels)
}

/// Hand-rolled PNG encoder (stored zlib blocks, no new crate):
/// signature, IHDR, one IDAT, IEND. Larger than a compressed
/// PNG (~5 MB at 1440x900) but dependency-free and exact.
///
/// Inputs are validated: a zero dimension, a pixel buffer
/// that is not exactly `width * height * 4` bytes (checked
/// arithmetic), or a raw scanline payload too large for one
/// PNG chunk returns an empty vector instead of a corrupt
/// file or a panic.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return Vec::new();
    };
    if width == 0 || height == 0 || rgba.len() != expected {
        return Vec::new();
    }
    // Raw payload: one filter byte per row plus the pixels;
    // the IDAT chunk length must fit a u32.
    let Some(raw_len) = expected.checked_add(height as usize) else {
        return Vec::new();
    };
    if raw_len > u32::MAX as usize - 1024 {
        return Vec::new();
    }
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(name);
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    }
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(width as usize * 4).take(height as usize) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut idat = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65_535).peekable();
    while let Some(block) = chunks.next() {
        idat.push(if chunks.peek().is_none() { 1 } else { 0 });
        idat.extend_from_slice(&(block.len() as u16).to_le_bytes());
        idat.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        idat.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    idat.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;
    use crate::engine::scan::{EntryId, FileNode, Node, Sum};

    fn node(
        name: &str,
        bytes: u64,
        category: Option<Kind>,
        children: Vec<Node>,
        loose: Vec<FileNode>,
    ) -> Node {
        Node {
            name: name.to_string(),
            path: PathBuf::from("/fixture").join(name),
            bytes,
            files: 0,
            denied: false,
            incomplete: false,
            protected: false,
            modified: 0,
            newest: 0,
            category,
            contains_checkout: false,
            identity: EntryId::default(),
            marks: 0,
            is_project: false,
            cache_tag: false,
            linked: false,
            gitdir: None,
            inspect_only: false,
            managed_data: false,
            contains_managed: false,
            configured: false,
            children,
            loose,
        }
    }

    fn file(name: &str, bytes: u64) -> FileNode {
        FileNode {
            name: name.to_string(),
            path: PathBuf::from("/fixture").join(name),
            bytes,
            modified: 0,
            identity: EntryId::default(),
        }
    }

    fn disk(root: Node) -> Disk {
        Disk {
            root,
            files: 0,
            denied: 0,
            nodes: 1,
            items: Vec::new(),
            sums: [Sum::default(); 15],
            bloat_bytes: 0,
            linked_worktrees: 0,
            cancelled: false,
        }
    }

    /// One bloat folder, two neutral folders, two loose media files.
    fn fixture() -> Disk {
        disk(node(
            "fixture",
            1_250_000,
            None,
            vec![
                node("node_modules", 600_000, Some(Kind::Node), vec![], vec![]),
                node("src", 300_000, None, vec![], vec![]),
                node("docs", 100_000, None, vec![], vec![]),
            ],
            vec![file("movie.mp4", 200_000), file("photo.jpg", 50_000)],
        ))
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    #[test]
    fn frame_is_exactly_width_times_height_bgra() {
        let frame = render_at(&fixture(), FrameSpec::new(320, 200), 1.0);
        assert_eq!(frame.pixels.len(), 320 * 200 * 4);
        assert_eq!(frame.cells, 5);
        assert_eq!(cell_count(&fixture(), FrameSpec::new(320, 200)), 5);
        assert_eq!(FrameSpec::UPSTREAM.width, 2880);
        assert_eq!(FrameSpec::UPSTREAM.height, 1800);
        assert_eq!(FrameSpec::UPSTREAM.byte_len(), 20_736_000);
    }

    #[test]
    fn frame_is_not_blank_and_bloat_is_red() {
        let pixels = render_frame(&fixture(), 320, 200);
        let colors: HashSet<&[u8; 4]> = pixels.as_chunks::<4>().0.iter().collect();
        // Background, bloat red, neutral glass, plum, rose at least.
        assert!(colors.len() >= 5, "only {} colours", colors.len());
        // BGRA: red channel at [2], green at [1], blue at [0]. The
        // bloat tile is strongly red; no other fixture colour is.
        let red = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| {
                px[2] > 100
                    && u16::from(px[2]) > u16::from(px[1]) * 3
                    && u16::from(px[2]) > u16::from(px[0]) * 3
            })
            .count();
        assert!(red > 1_000, "only {red} red pixels");
        assert!(pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }

    #[test]
    fn rendering_is_deterministic() {
        let first = render_frame(&fixture(), 320, 200);
        let second = render_frame(&fixture(), 320, 200);
        assert_eq!(first, second);
        // Pinned so a layout/palette change is a deliberate test edit.
        assert_eq!(fnv1a(&first), 0xb2bc_244b_167f_3361);
    }

    #[test]
    fn empty_disk_is_background_only() {
        let empty = disk(node("empty", 0, None, vec![], vec![]));
        let frame = render_at(&empty, FrameSpec::new(64, 40), 1.0);
        assert_eq!(frame.cells, 0);
        assert_eq!(frame.pixels.len(), 64 * 40 * 4);
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| *px == BACKGROUND)
        );
    }

    #[test]
    fn growth_progress_starts_empty_and_ends_at_the_finished_map() {
        let spec = FrameSpec::new(320, 200);
        let start = render_at(&fixture(), spec, 0.0);
        assert!(
            start
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| *px == BACKGROUND)
        );
        let middle = render_at(&fixture(), spec, 0.5);
        assert_ne!(middle.pixels, start.pixels);
        assert_ne!(middle.pixels, render_frame(&fixture(), 320, 200));
        assert_eq!(
            render_at(&fixture(), spec, 1.0).pixels,
            render_frame(&fixture(), 320, 200)
        );
        // Out-of-range progress clamps instead of panicking.
        assert_eq!(
            render_at(&fixture(), spec, 2.0).pixels,
            render_frame(&fixture(), 320, 200)
        );
        assert_eq!(render_at(&fixture(), spec, f64::NAN).pixels, start.pixels);
    }

    #[test]
    fn render_mode_parses_mode_arg() {
        assert_eq!(parse_render_mode(""), MaterialMode::Flat);
        assert_eq!(parse_render_mode("flat"), MaterialMode::Flat);
        assert_eq!(parse_render_mode("liquid"), MaterialMode::Liquid);
        assert_eq!(parse_render_mode("flow"), MaterialMode::Liquid);
        assert_eq!(parse_render_mode("intro"), MaterialMode::Liquid);
        assert_eq!(parse_render_mode("3d"), MaterialMode::ThreeD);
        assert_eq!(parse_render_mode("bogus"), MaterialMode::Flat);
        // Exact case only: capitals are unknown words.
        assert_eq!(parse_render_mode("FLOW"), MaterialMode::Flat);
        assert_eq!(parse_render_mode("Liquid"), MaterialMode::Flat);
        assert_eq!(parse_shot_mode("REVIEW"), ShotMode::Flat);
        // Flat through the mode entry point is the pinned frame.
        let spec = FrameSpec::new(320, 200);
        assert_eq!(
            render_at_mode(&fixture(), spec, 1.0, MaterialMode::Flat).pixels,
            render_frame(&fixture(), 320, 200)
        );
        assert_eq!(cell_count_mode(&fixture(), spec, MaterialMode::Flat), 5);
    }

    #[test]
    fn liquid_and_3d_frames_are_full_and_differ_from_flat() {
        let spec = FrameSpec::new(320, 200);
        let flat = render_frame(&fixture(), 320, 200);
        for mode in [MaterialMode::Liquid, MaterialMode::ThreeD] {
            let frame = render_at_mode(&fixture(), spec, 1.0, mode);
            assert_eq!(frame.pixels.len(), 320 * 200 * 4, "{mode:?}");
            assert!(frame.cells > 0, "{mode:?}");
            assert_eq!(frame.cells, cell_count_mode(&fixture(), spec, mode));
            let colors: HashSet<&[u8; 4]> = frame.pixels.as_chunks::<4>().0.iter().collect();
            assert!(colors.len() > 5, "{mode:?} only {} colours", colors.len());
            assert!(
                frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| px[3] == 255)
            );
            assert_ne!(frame.pixels, flat, "{mode:?} matches flat");
            // Deterministic: same disk, same bytes.
            assert_eq!(
                render_at_mode(&fixture(), spec, 1.0, mode).pixels,
                frame.pixels
            );
            // Growth starts from the bare background in every mode
            // (near-black for liquid/3D, the pinned flat slate).
            let start = render_at_mode(&fixture(), spec, 0.0, mode);
            assert!(
                start
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| *px == bgra(BG_HEX)),
                "{mode:?} start is not background"
            );
        }
        // The bloat vessel reads red in liquid mode: the liquid
        // gradient's fresh skin is strongly red over dark glass.
        let liquid = render_at_mode(&fixture(), spec, 1.0, MaterialMode::Liquid);
        let red = liquid
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[2] > 100 && u16::from(px[2]) > u16::from(px[1]) * 3)
            .count();
        assert!(red > 100, "only {red} red liquid pixels");
    }

    #[test]
    fn shot_is_full_window_with_sidebar_and_marble() {
        for three_d in [false, true] {
            let (width, height, pixels) = render_shot(&fixture(), three_d, 1_800_000_000, 0.0);
            assert_eq!((width, height), (SHOT_WIDTH, SHOT_HEIGHT));
            assert_eq!(pixels.len(), 1440 * 900 * 4);
            let colors: HashSet<&[u8; 4]> = pixels.as_chunks::<4>().0.iter().collect();
            assert!(colors.len() > 60, "{three_d} only {} colours", colors.len());
            // Sidebar (x > 1100) and map both painted, red present.
            let red = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 110 && u16::from(px[0]) > u16::from(px[1]) * 3)
                .count();
            assert!(red > 5_000, "{three_d} only {red} red pixels");
            let sidebar_lit = (0..900usize)
                .flat_map(|y| (1122..1418usize).map(move |x| (y * 1440 + x) * 4))
                .filter(|at| pixels[*at] > 40 || pixels[*at + 1] > 40)
                .count();
            assert!(sidebar_lit > 3_000, "{three_d} sidebar {sidebar_lit}");
            // Deterministic.
            assert_eq!(
                render_shot(&fixture(), three_d, 1_800_000_000, 0.0).2,
                pixels
            );
        }
    }

    #[test]
    fn shot_modes_have_reference_dimensions_and_no_drop_blob() {
        for (mode, dims) in [
            (ShotMode::Review, (1200, 750)),
            (ShotMode::Updates, (900, 784)),
            (ShotMode::MenuBar, (692, 688)),
        ] {
            let (w, h, pixels) = render_shot_mode(&fixture(), mode, 1_800_000_000, 0.0);
            assert_eq!((w, h), dims, "{mode:?}");
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert_eq!(
                render_shot_mode(&fixture(), mode, 1_800_000_000, 0.0).2,
                pixels
            );
            let red = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 110 && u16::from(px[0]) > u16::from(px[1]) * 3)
                .count();
            assert!(red > 500, "{mode:?} only {red} red pixels");
        }
        assert_eq!(parse_shot_mode("review"), ShotMode::Review);
        assert_eq!(parse_shot_mode("menu-bar"), ShotMode::MenuBar);
        // Drop gauge at low share: no light disc in dark glass
        // above the surface (grey-blob regression).
        let mut canvas = Canvas::new(88, 101, hex_col(BG_HEX));
        paint_drop(&mut canvas, Rect::new(0.0, 0.0, 88.0, 101.0), Some(0.22), FROZEN_CLOCK);
        let at = ((101.0 * 0.60) as usize * 88 + 31) * 4;
        let px = &canvas.pixels[at..at + 4];
        assert!(px[0] < 90 && px[1] < 60, "blob pixel {px:?}");
    }

    #[test]
    fn png_encoder_writes_a_valid_signature_and_ihdr() {
        let rgba = vec![10u8, 20, 30, 255, 40, 50, 60, 255];
        let png = encode_png(2, 1, &rgba);
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &1u32.to_be_bytes());
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        // Invalid inputs encode to nothing, never a corrupt PNG.
        assert!(encode_png(0, 1, &[]).is_empty());
        assert!(encode_png(1, 0, &[]).is_empty());
        assert!(encode_png(0, 0, &[]).is_empty());
        assert!(encode_png(2, 2, &rgba).is_empty(), "short buffer");
        assert!(encode_png(1, 1, &rgba).is_empty(), "long buffer");
        assert!(encode_png(u32::MAX, u32::MAX, &[]).is_empty());
    }

    #[test]
    fn playback_progress_matches_the_scan_clock() {
        // A 2 s scan at speed 1 finishes at frame 120; at speed 4,
        // frame 30. Half-way frames are half grown.
        assert_eq!(playback_progress(0, 1.0, 2.0), 0.0);
        assert_eq!(playback_progress(60, 1.0, 2.0), 0.5);
        assert_eq!(playback_progress(120, 1.0, 2.0), 1.0);
        assert_eq!(playback_progress(30, 4.0, 2.0), 1.0);
        assert_eq!(playback_progress(600, 1.0, 2.0), 1.0);
        assert_eq!(playback_progress(0, 1.0, 0.0), 1.0);
        assert_eq!(playback_progress(600, 0.0, 2.0), 0.0);
        assert_eq!(playback_progress(600, f64::NAN, 2.0), 0.0);
        assert_eq!(playback_progress(600, f64::INFINITY, 2.0), 1.0);
        assert_eq!(playback_progress(600, 1.0, f64::INFINITY), 0.0);
        // Infinite/negative TO is rejected, not cast endless.
        assert_eq!(render_frame_count(2.0), Some(120));
        assert_eq!(render_frame_count(0.0), Some(0));
        assert_eq!(render_frame_count(f64::INFINITY), None);
        assert_eq!(render_frame_count(f64::NAN), None);
        assert_eq!(render_frame_count(-1.0), None);
    }
}
