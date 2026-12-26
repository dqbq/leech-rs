//! Headless `--render` frames: a pure CPU rasterizer for the treemap,
//! ported in shape from upstream `shots.blood`.
//!
//! Upstream renders a scripted visit at 1440x900 logical points with a
//! 2x pixel size, writing BGRA frames to stdout on a 60 fps clock:
//! `leech ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]`. The scan
//! runs first and is played back with the arrival times of its batches.
//!
//! Deviations in this port, stated plainly:
//! - No text, no window chrome: the frame is the treemap alone,
//!   filling the whole frame. The default material is flat: tiles
//!   use the GPUI view's palette (see `ui::folder_color` /
//!   `ui::file_color`), with bloat shaded per [`Kind`] and neutral
//!   folders shaded by a name hash so neighbouring tiles stay
//!   apart; the UI paints both flat.
//! - `MODE` selects the material through [`parse_render_mode`]:
//!   `liquid` (and upstream's scripted `flow` / `intro`, whose
//!   actions are not ported) paints the nested frame layout with
//!   glass gradients, wavy liquid surfaces and skin strips from
//!   [`super::material`]; `3d` paints the detail layout as
//!   projected, extruded slabs. Both are CPU approximations of
//!   the shader material, not pixel-identical to it. The flat
//!   default is byte-identical to before MODE existed.
//! - Scan playback is approximated, not replayed batch by batch. The
//!   scan runs once, timed; each frame's growth progress is
//!   `frame_time * SPEED / scan_seconds` (see [`playback_progress`]),
//!   and tiles grow into their final rects in size order. A fast scan
//!   therefore reaches the finished map within a frame or two unless
//!   `SPEED` is small, where upstream would show batches arriving.
//!
//! Rendering is deterministic: the same [`Disk`] at the same size and
//! progress always produces the same bytes. Entries sort by size with
//! name/path tie-breaks and no hash-map iteration is involved.

use std::cmp::Reverse;
use std::path::PathBuf;

use super::classify::Kind;
use super::filter::{AGE_LABELS, Filter, SIZE_LABELS};
use super::format::{age_text, count_text, size_text};
use super::frames::{FrameCell, FrameOptions, layout_frames};
use super::inspect::item_title;
use super::material::{
    BG_HEX, BONE_HEX, DEFAULT_TURN, FRESH_HEX, FaceKind,
    GLASS_TINT, MaterialMode, PILL_ON_HEX, Point, Rgba, SEARCH_BORDER_HEX, SOLID_HEX,
    TUBE_BORDER_HEX, TUBE_KEEP_HEX, TUBE_RED_HEX, Vessel, air_glow, drop_outline, dry_tint,
    extrude_polygon, face_shade, glass_stops, layer_projection, layer_target, liquid_color,
    liquid_reach, marble_pool, marble_vein, point_in_polygon, sample_gradient, seed_of, skin_color,
    skin_glow, stir_wave_y, vein_path, wall_factor,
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

    /// Bytes per BGRA frame: `width * height * 4`.
    pub fn byte_len(&self) -> usize {
        (self.width as u64 * self.height as u64 * 4) as usize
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
    let cells = layout_cells(disk, spec);
    let mut pixels = BACKGROUND
        .as_slice()
        .repeat(spec.width as usize * spec.height as usize);
    if spec.width == 0 || spec.height == 0 {
        return Frame { pixels, cells: 0 };
    }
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

/// Parse the `--render` MODE argument into a material. Unknown
/// words fall back to flat, as the renderer did when MODE was
/// accepted and ignored.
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
    // Liquid/3D sit on the upstream near-black; the flat frame
    // keeps its pinned background byte-for-byte.
    let mut pixels = bgra(BG_HEX)
        .as_slice()
        .repeat(spec.width as usize * spec.height as usize);
    if spec.width == 0 || spec.height == 0 {
        return Frame { pixels, cells: 0 };
    }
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
    ((frame as f64 / 60.0) * speed / scan_seconds).clamp(0.0, 1.0)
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

    let total: u64 = entries.iter().map(|entry| entry.bytes).sum();
    // Logical area: the frame is LOGICAL_WIDTH points wide, however
    // many pixels that is, so the minimum cell keeps its point size.
    let logical_area = LOGICAL_WIDTH * (spec.height as f64 * LOGICAL_WIDTH / spec.width as f64);
    let min_bytes = (total as f64 * MIN_CELL_AREA_PT / logical_area) as u64 + 1;
    let mut kept: Vec<Entry> = Vec::new();
    let mut rest_bytes: u64 = 0;
    for entry in entries {
        if kept.len() < MAX_CELLS && entry.bytes >= min_bytes {
            kept.push(entry);
        } else {
            rest_bytes += entry.bytes;
        }
    }
    if rest_bytes >= min_bytes && !kept.is_empty() {
        kept.push(Entry {
            name: "small files".to_string(),
            path: PathBuf::new(),
            bytes: rest_bytes,
            color: REST_COLOR,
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

/// Paint one liquid/glass cell: glass gradient for dry tiles, and
/// for a vessel a wavy surface with a bright skin strip on its
/// far edge and depth-graded liquid below. Frames paint darker
/// glass with a lighter head band; their children paint over.
fn paint_liquid(pixels: &mut [u8], spec: FrameSpec, scale: f64, cell: &FrameCell, rect: Rect) {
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
    let marble_scale = (rect.w.min(rect.h) as f32 * 0.55).clamp(36.0, 110.0);
    let radius = if cell.is_group { 11.0 } else { 9.0 };
    // Groups are frames, not vessels: no liquid of their own.
    let level = if cell.is_group { 0.0 } else { cell.level() };
    let vessel = Vessel::with_level(rect.w, rect.h, level);
    let wet = level > 0.0015;
    let reach = liquid_reach(rect.h as f32);
    let small = rect.w.min(rect.h) as f32;
    // Per-column surface: front edge with the wave, back edge a
    // lip above it; per-column wall darkening at the glass.
    let columns: Vec<(f64, f64, f32)> = (x0..x1)
        .map(|x| {
            let local_x = (x as f64 + 0.5) / scale - rect.x;
            let front = vessel.surface_y + stir_wave_y(local_x, rect.w, RENDER_STIR);
            let back = (front - vessel.lip).max(0.0);
            let inset_x = local_x.min(rect.w - local_x).max(0.0) as f32;
            (front, back, wall_factor(inset_x, small))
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
        let liquid = liquid_color(sunk, reach).plus(skin_glow(sunk));
        let row = y as usize * stride;
        for (index, x) in (x0..x1).enumerate() {
            let (front, back, wall) = columns[index];
            let local_x = (x as f64 + 0.5) / scale - rect.x;
            // Rounded corners: outside the corner arc the tile
            // does not paint, leaving the frame gap showing.
            let corner_x = local_x.min(rect.w - local_x);
            let corner_y = local_y.min(rect.h - local_y);
            if corner_x < radius && corner_y < radius {
                let dx = radius - corner_x;
                let dy = radius - corner_y;
                if dx * dx + dy * dy > radius * radius {
                    continue;
                }
            }
            // Liquid marble: vein crests brighten toward bone,
            // pools deepen; dry glass gets the same web fainter.
            let vein = marble_vein(seed, local_x as f32, local_y as f32, marble_scale);
            let pool = marble_pool(seed, local_x as f32, local_y as f32, marble_scale);
            let marble = |base: Rgba, strength: f32| {
                base.scaled(0.72 + 0.45 * pool)
                    .plus(Rgba::rgb(0.30, 0.20, 0.19).scaled(vein * strength))
            };
            let color = if !wet {
                if cell.is_group {
                    glass
                } else {
                    marble(glass, 0.55)
                }
            } else if local_y < back {
                marble(glass, 0.4).plus(air_glow((back - local_y) as f32, small))
            } else if local_y < front {
                let across = ((local_y - back) / (front - back).max(0.5)) as f32;
                skin_color(across)
            } else {
                marble(liquid, 0.85).scaled(wall)
            };
            // Inner glow rim on wet tiles, top light band.
            let inset = corner_x.min(corner_y) as f32;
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
    let corners = projection.project_rect(map, rect);
    let depth =
        (rect.w.min(rect.h) * 0.10).clamp(1.5, 13.0) * if cell.is_group { 0.4 } else { 1.0 };
    let faces = extrude_polygon(corners, depth, DEFAULT_TURN);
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

/// RGBA canvas for the shot renderer; sRGB bytes, source-over.
struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32, background: Col) -> Self {
        let pixels = [background[0], background[1], background[2], 255]
            .repeat(width as usize * height as usize);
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
        let x0 = rect.x.floor() as i32;
        let y0 = rect.y.floor() as i32;
        let x1 = (rect.x + rect.w).ceil() as i32;
        let y1 = (rect.y + rect.h).ceil() as i32;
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

    fn stroke_rounded_rect(&mut self, rect: Rect, radius: f64, color: Col, alpha: f32) {
        let x0 = rect.x.floor() as i32;
        let y0 = rect.y.floor() as i32;
        let x1 = (rect.x + rect.w).ceil() as i32;
        let y1 = (rect.y + rect.h).ceil() as i32;
        for y in y0..y1 {
            for x in x0..x1 {
                let local_x = f64::from(x) + 0.5 - rect.x;
                let local_y = f64::from(y) + 0.5 - rect.y;
                let edge = local_x
                    .min(rect.w - local_x)
                    .min(local_y)
                    .min(rect.h - local_y);
                if !(0.0..1.2).contains(&edge) {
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
                self.blend(x, y, color, alpha);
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
        for y in min_y.floor() as i32..max_y.ceil() as i32 {
            for x in min_x.floor() as i32..max_x.ceil() as i32 {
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
        for y in min_y.floor() as i32..max_y.ceil() as i32 {
            for x in min_x.floor() as i32..max_x.ceil() as i32 {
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

    fn circle(&mut self, center: Point, radius: f64, color: Col, alpha: f32) {
        for y in (center.y - radius).floor() as i32..(center.y + radius).ceil() as i32 {
            for x in (center.x - radius).floor() as i32..(center.x + radius).ceil() as i32 {
                let dist = ((f64::from(x) + 0.5 - center.x).powi(2)
                    + (f64::from(y) + 0.5 - center.y).powi(2))
                .sqrt();
                if dist <= radius {
                    self.blend(x, y, color, alpha);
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

/// One marble tile body: dry tinted glass above the liquid
/// surface, saturated red marble below it, vein crests toward
/// bone, pools deepening, top light band and inner glow rim on
/// wet tiles. `level` is the bloat share.
fn marble_tile(canvas: &mut Canvas, rect: Rect, seed: u64, dry_hex: u32, level: f64, alpha: f32) {
    let radius = (rect.w.min(rect.h) * 0.20).min(14.0);
    // Shader dry tint: tint*(0.9-0.52*down); wet blood fresh->deep
    // with reach-based falloff (liquid.blood coefficients).
    let dry_top = scale_col(hex_col(dry_hex), 0.98);
    let dry_bottom = scale_col(hex_col(dry_hex), 0.42);
    let wet_top = hex_col(0xd8152d);
    let wet_bottom = hex_col(0x2b0208);
    let vessel = Vessel::with_level(rect.w, rect.h, level);
    let wet = level > 0.0015;
    let scale = (rect.w.min(rect.h) as f32 * 0.55).clamp(36.0, 110.0);
    let x0 = rect.x.floor() as i32;
    let y0 = rect.y.floor() as i32;
    let x1 = (rect.x + rect.w).ceil() as i32;
    let y1 = (rect.y + rect.h).ceil() as i32;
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
            let surface = vessel.surface_y + stir_wave_y(local_x, rect.w, RENDER_STIR);
            let in_liquid = wet && local_y >= surface;
            let t = (local_y / rect.h.max(1.0)) as f32;
            let base = if in_liquid {
                let reach = (rect.h * 0.9).clamp(40.0, 420.0);
                let sunk = (((local_y - surface) / reach) as f32).clamp(0.0, 1.0);
                lerp_col(wet_top, wet_bottom, sunk.powf(0.55))
            } else if wet {
                // Air above the surface is dark glass with a red
                // air-glow, never the light dry tint (that grey
                // band was the visible mismatch).
                let glow = ((surface - local_y) / 34.0).clamp(0.0, 1.0) as f32;
                lerp_col(hex_col(0x4a0a12), hex_col(0x14060a), glow)
            } else {
                lerp_col(dry_top, dry_bottom, t)
            };
            let vein = marble_vein(seed, local_x as f32, local_y as f32, scale);
            let pool = marble_pool(seed, local_x as f32, local_y as f32, scale);
            let label_fade = if local_y < 62.0 {
                (local_y / 62.0) as f32
            } else {
                1.0
            };
            let strength = if in_liquid { 0.34 } else { 0.16 * label_fade };
            let mut color = scale_col(base, 0.86 + 0.26 * pool);
            color = lerp_col(color, hex_col(BONE_HEX), vein * strength);
            if in_liquid {
                // Bright skin just under the surface, glow rim,
                // and the light band across the top of the tile.
                let sunk = (local_y - surface) as f32;
                if sunk < 3.0 {
                    // Lip face band skin (0.36,0.016,0.020)->(1,0.215,0.150).
                    color = lerp_col(color, hex_col(0xff6a55), (1.0 - sunk / 3.0) * 0.62);
                }
                // Caustic ridge just under the surface.
                let reach = (rect.h * 0.9).clamp(40.0, 420.0) as f32;
                let caustic = vein.powi(3) * (-sunk / (reach * 0.2)).exp() * 0.62;
                color = lerp_col(color, hex_col(0xffb3a3), caustic.clamp(0.0, 0.5));
                let inset = corner_x.min(corner_y) as f32;
                if inset < 3.0 {
                    color = lerp_col(color, hex_col(FRESH_HEX), (1.0 - inset / 3.0) * 0.5);
                }
                // (top light band removed: air is dark glass)
            }
            canvas.blend(x, y, color, alpha);
        }
    }
}

/// Blood drop: logo (level `None`, full) or gauge (liquid fills
/// `level` of the height under a wavy surface, dark glass above).
fn paint_drop(canvas: &mut Canvas, rect: Rect, level: Option<f64>) {
    let outline: Vec<Point> = drop_outline(rect.w, rect.h)
        .into_iter()
        .map(|p| Point::new(rect.x + p.x, rect.y + p.y))
        .collect();
    let fill = level.unwrap_or(1.0).clamp(0.0, 1.0);
    // Shader surface: 0.936 - 0.896*level of the height, lip
    // 0.041*sqrt(1-x^2) (liquid.blood FLOW_SHADER mode -2).
    let surface_t = 0.936 - 0.896 * fill;
    let x0 = rect.x.floor() as i32;
    let y0 = rect.y.floor() as i32;
    let x1 = (rect.x + rect.w).ceil() as i32;
    let y1 = (rect.y + rect.h).ceil() as i32;
    for y in y0..y1 {
        for x in x0..x1 {
            let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
            if !point_in_polygon(&outline, px, py) {
                continue;
            }
            let u = ((px - rect.x) / rect.w.max(1.0)) as f32; // 0..1
            let v = ((py - rect.y) / rect.h.max(1.0)) as f32;
            let xn = (u - 0.5) * 2.0;
            let lip = 0.041 * (1.0 - xn * xn).max(0.0).sqrt();
            let wave = ((u * 9.0).sin() * 0.006) as f64;
            let surface = surface_t - f64::from(lip) + wave;
            let color = if f64::from(v) >= surface {
                // Wine (0.93,0.006,0.026)->(0.19,0.0009,0.009) linear.
                let sunk = ((f64::from(v) - surface) / (1.0 - surface).max(0.05)) as f32;
                let mut c = lerp_col(hex_col(0xf0223c), hex_col(0x3d0209), sunk.powf(0.6));
                // Face band just under the surface.
                if sunk < 0.08 {
                    c = lerp_col(c, hex_col(0xff7a6a), (1.0 - sunk / 0.08) * 0.45);
                }
                // Rising bubbles: 7 seeded discs, only in liquid.
                for i in 0..7 {
                    let bx = 0.30 + 0.40 * hash01(&format!("drop-bubble-x{i}"));
                    let by = surface + 0.10 + 0.75 * hash01(&format!("drop-bubble-y{i}"));
                    let br = 0.012 + 0.020 * hash01(&format!("drop-bubble-r{i}"));
                    let d = ((f64::from(u) - bx).powi(2)
                        + ((f64::from(v) - by) * rect.h / rect.w.max(1.0)).powi(2))
                    .sqrt();
                    if d < br {
                        c = lerp_col(c, hex_col(0xffc9c4), 0.35 * (1.0 - (d / br) as f32));
                    }
                }
                c
            } else {
                // Dark glass above the surface; no disc highlight
                // (the old white circles were the grey blob).
                lerp_col(hex_col(0x1c050a), hex_col(0x0d0205), v)
            };
            // Shoulder reflections + rim, exp falloffs from shader.
            let edge = {
                let dx = (u - 0.5).abs() * 2.0;
                (1.0 - dx).clamp(0.0, 1.0)
            };
            let shoulder = (-((edge - 0.050) * 84.0).powi(2)).exp() * 0.20;
            let rim = (-edge * 112.0).exp() * 0.35;
            let color = lerp_col(color, hex_col(0xff9a8a), (shoulder + rim).clamp(0.0, 0.55));
            canvas.blend(x, y, color, 1.0);
        }
    }
    let mut rim = outline.clone();
    if let Some(first) = outline.first() {
        rim.push(*first);
    }
    canvas.stroke_polyline(&rim, 1.2, hex_col(0xd8455a), 0.55);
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
    // Halo pass under strongly wet tiles, as upstream.
    for cell in &cells {
        if !cell.is_group && cell.level() > 0.5 {
            let rect = at(cell.rect);
            canvas.rounded_rect(
                Rect::new(rect.x - 7.0, rect.y - 7.0, rect.w + 14.0, rect.h + 14.0),
                14.0,
                hex_col(FRESH_HEX),
                0.16,
            );
        }
    }
    for cell in &cells {
        let rect = at(cell.rect);
        if cell.is_group {
            canvas.gradient_rect(rect, 11.0, hex_col(0x171114), hex_col(0x0d090a), false, 1.0);
            canvas.stroke_rounded_rect(rect, 11.0, hex_col(BONE_HEX), 0.14);
            if cell.head_height > 0.0 {
                let (size, alpha) = if cell.depth == 0 {
                    (12.5, 0.92)
                } else {
                    (11.0, 0.62)
                };
                let name = crate::fonts::fit(Face::SansSemiBold, &cell.title, size, rect.w - 18.0);
                draw_text(
                    canvas,
                    rect.x + 9.0,
                    rect.y + (cell.head_height - size) / 2.0,
                    size,
                    hex_col(BONE_HEX),
                    alpha,
                    Face::SansSemiBold,
                    &name,
                );
                draw_text_right(
                    canvas,
                    rect.x + rect.w - 8.0,
                    rect.y + (cell.head_height - 11.0) / 2.0,
                    11.0,
                    hex_col(BONE_HEX),
                    alpha * 0.62,
                    Face::Sans,
                    &size_text(cell.bytes),
                );
            }
            continue;
        }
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
            cell.level(),
            1.0,
        );
        canvas.stroke_rounded_rect(rect, 9.0, hex_col(BONE_HEX), 0.16);
        // Hero label on a large cleanup tile: title, detail and
        // the serif size at the bottom-left, as upstream.
        let hero = cell.is_item && rect.w > 174.0 && rect.h > 111.0;
        if hero {
            let relative = cell
                .path
                .strip_prefix(&disk.root.path)
                .unwrap_or(&cell.path);
            let title = relative
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(|parent| parent.display().to_string())
                .unwrap_or_else(|| cell.name.clone());
            let age = disk
                .items
                .iter()
                .find(|item| item.path == cell.path)
                .map(|item| age_text(now.saturating_sub(item.newest) / 86_400))
                .unwrap_or_else(|| "today".to_string());
            let big = rect.w > 260.0 && rect.h > 150.0;
            let number = if big { 36.0 } else { 24.0 };
            let base = rect.y + rect.h - if big { 100.0 } else { 85.0 };
            draw_text(
                canvas,
                rect.x + 14.0,
                base,
                14.0,
                hex_col(BONE_HEX),
                1.0,
                Face::SansSemiBold,
                &crate::fonts::fit(Face::SansSemiBold, &title, 14.0, rect.w - 28.0),
            );
            draw_text(
                canvas,
                rect.x + 14.0,
                base + 20.0,
                12.0,
                hex_col(BONE_HEX),
                0.80,
                Face::SansMedium,
                &format!("{}  ·  {}", cell.name, age),
            );
            draw_text(
                canvas,
                rect.x + 14.0,
                base + 39.0,
                number,
                hex_col(BONE_HEX),
                1.0,
                Face::Serif,
                &size_text(cell.bytes),
            );
        } else if rect.w > 46.0 && rect.h > 22.0 {
            let size = if rect.w > 140.0 && rect.h > 80.0 {
                13.0
            } else {
                11.0
            };
            let name = if cell.is_rest {
                "small files".to_string()
            } else {
                cell.title.clone()
            };
            draw_text(
                canvas,
                rect.x + 7.0,
                rect.y + 5.0,
                size,
                hex_col(BONE_HEX),
                if cell.is_rest { 0.38 } else { 1.0 },
                Face::SansMedium,
                &crate::fonts::fit(Face::SansMedium, &name, size, rect.w - 14.0),
            );
            if rect.h > 40.0 {
                draw_text(
                    canvas,
                    rect.x + 7.0,
                    rect.y + 5.0 + size * 1.35,
                    11.0,
                    hex_col(BONE_HEX),
                    0.91,
                    Face::Sans,
                    &size_text(cell.bytes),
                );
            }
        }
    }
    // Review selected outline: inside-edge 2.25pt bone band +
    // white halo, following vessel radius (look.blood).
    for cell in &cells {
        if selected
            .iter()
            .any(|path| path == &cell.path || path == &cell.deep_path)
        {
            let rect = at(cell.rect);
            canvas.stroke_rounded_rect(
                Rect::new(rect.x - 3.0, rect.y - 3.0, rect.w + 6.0, rect.h + 6.0),
                12.0,
                hex_col(0xffffff),
                0.35,
            );
            for inset in [0.0, 1.0, 2.0] {
                canvas.stroke_rounded_rect(
                    Rect::new(
                        rect.x + inset,
                        rect.y + inset,
                        rect.w - inset * 2.0,
                        rect.h - inset * 2.0,
                    ),
                    9.0,
                    hex_col(0xf4eae4),
                    0.95,
                );
            }
        }
    }
}

/// Paint the 3D cutaway into `map`: up to three detail layers
/// along the heaviest bloat branch, red branch region, dark grey
/// rest, vein tube between layer anchors, LEVEL gutter labels
/// and dark label chips.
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
    for (layer, node) in chain.iter().enumerate() {
        let projection = layer_projection(full, layer, layers, 1.0, DEFAULT_TURN);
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
        for cell in &cells {
            let corners = projection.project_rect(full, cell.rect);
            let corners: [Point; 4] = corners.map(|p| Point::new(map.x + p.x, map.y + p.y));
            let depth = if cell.depth == 0 { 13.0 } else { 5.0 };
            let faces = extrude_polygon(corners, depth, DEFAULT_TURN);
            let on_branch = cell.is_item
                || branch.is_some_and(|path| {
                    cell.path == *path
                        || path.starts_with(&cell.path)
                        || cell.path.starts_with(path)
                });
            let base = if on_branch {
                hex_col(0xc40f27)
            } else if cell.is_group {
                hex_col(0x241b1e)
            } else {
                hex_col(0x2e2428)
            };
            canvas.fill_polygon(
                &faces.side_b,
                scale_col(base, face_shade(FaceKind::SideB)),
                1.0,
            );
            canvas.fill_polygon(
                &faces.side_a,
                scale_col(base, face_shade(FaceKind::SideA)),
                1.0,
            );
            // Marble roof: vein field in flat-map coordinates so
            // it shears with the slab.
            let seed = seed_of(&cell.path.to_string_lossy());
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
            for y in min_y.floor() as i32..max_y.ceil() as i32 {
                for x in min_x.floor() as i32..max_x.ceil() as i32 {
                    let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                    if !point_in_polygon(&faces.roof, px, py) {
                        continue;
                    }
                    let flat = projection.unproject(full, px - map.x, py - map.y);
                    let vein = marble_vein(
                        seed,
                        (flat.x - cell.rect.x) as f32,
                        (flat.y - cell.rect.y) as f32,
                        80.0,
                    );
                    let pool = marble_pool(
                        seed,
                        (flat.x - cell.rect.x) as f32,
                        (flat.y - cell.rect.y) as f32,
                        80.0,
                    );
                    let color = lerp_col(
                        scale_col(base, 0.78 + 0.40 * pool),
                        hex_col(if on_branch { 0xff8a7a } else { BONE_HEX }),
                        vein * if on_branch { 0.38 } else { 0.16 },
                    );
                    canvas.blend(x, y, color, 1.0);
                }
            }
            let mut rim = faces.roof.to_vec();
            rim.push(faces.roof[0]);
            canvas.stroke_polyline(&rim, 1.0, hex_col(BONE_HEX), 0.18);
            if cell.depth == 0 && on_branch && anchor.is_none() {
                let center = projection.project(
                    full,
                    cell.rect.x + cell.rect.w / 2.0,
                    cell.rect.y + cell.rect.h / 2.0,
                );
                anchor = Some(Point::new(map.x + center.x, map.y + center.y));
            }
        }
        if let Some(anchor) = anchor {
            anchors.push(anchor);
        }
        // LEVEL gutter label and depth-0 chips.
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
            if projected_w < 90.0 || projected_h < 30.0 {
                continue;
            }
            let center = projection.project(
                full,
                cell.rect.x + cell.rect.w / 2.0,
                cell.rect.y + cell.rect.h / 2.0,
            );
            let chip_w = (projected_w - 12.0).min(155.0);
            let chip = Rect::new(
                map.x + center.x - chip_w / 2.0,
                map.y + center.y - 21.0,
                chip_w,
                43.0,
            );
            canvas.rounded_rect(chip, 5.0, hex_col(BG_HEX), 0.91);
            draw_text(
                canvas,
                chip.x + 7.0,
                chip.y + 3.0,
                14.0,
                hex_col(BONE_HEX),
                1.0,
                Face::SansSemiBold,
                &crate::fonts::fit(Face::SansMedium, &cell.title, 12.0, chip_w - 16.0),
            );
            draw_text(
                canvas,
                chip.x + 7.0,
                chip.y + 23.0,
                12.0,
                hex_col(0xffc9c4),
                1.0,
                Face::SansMedium,
                &size_text(cell.bytes),
            );
        }
    }
    // Vein tube between anchors: glow passes, core, nodes, funnel.
    if anchors.len() > 1 {
        let path = vein_path(&anchors);
        canvas.stroke_polyline(&path, 11.0, hex_col(FRESH_HEX), 0.16);
        canvas.stroke_polyline(&path, 6.0, hex_col(FRESH_HEX), 0.35);
        canvas.stroke_polyline(&path, 2.6, hex_col(0xff4654), 0.95);
        for (index, point) in path.iter().enumerate() {
            if index % 7 == 3 {
                canvas.circle(*point, 2.6, hex_col(0xff8a7a), 0.9);
            }
        }
        if let Some(top) = anchors.last() {
            canvas.circle(*top, 9.0, hex_col(FRESH_HEX), 0.35);
            canvas.circle(*top, 5.0, hex_col(0xff4654), 0.9);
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
    paint_drop(&mut canvas, Rect::new(16.0, 10.0, 30.0, 34.0), None);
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
        // Liquid bar: level 0.84, curved swinging end, lip light,
        // text band darkened, vertical fresh->deep falloff.
        for px in inner_x as i32..(inner_x + inner_w).ceil() as i32 {
            for py in y as i32..(y + 29.0).ceil() as i32 {
                let lx = f64::from(px) + 0.5 - inner_x;
                let ly = f64::from(py) + 0.5 - y;
                if lx < 0.0 || ly < 0.0 || lx > inner_w || ly > 29.0 {
                    continue;
                }
                let cx = lx.min(inner_w - lx);
                let cy = ly.min(29.0 - ly);
                if cx < 7.0 && cy < 7.0 {
                    let dx = 7.0 - cx;
                    let dy = 7.0 - cy;
                    if dx * dx + dy * dy > 49.0 {
                        continue;
                    }
                }
                let swing = 3.0 * ((ly / 29.0) * std::f64::consts::PI).sin();
                if lx > bar_w + swing - 3.0 {
                    continue;
                }
                let v = (ly / 29.0) as f32;
                let mut c = lerp_col(hex_col(0xb81128), hex_col(0x5a0714), v);
                if ly < 3.0 {
                    c = lerp_col(c, hex_col(0xff8a7a), (1.0 - ly as f32 / 3.0) * 0.35);
                }
                // Text band: darken behind the label line.
                let band = (-((ly - 14.5) / 7.0).powi(2)).exp() as f32;
                c = scale_col(c, 1.0 - 0.54 * band);
                if lx > bar_w + swing - 6.0 {
                    c = lerp_col(c, hex_col(0xff6a55), 0.35);
                }
                canvas.blend(px, py, c, 1.0);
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
    paint_drop(&mut canvas, Rect::new(16.0, 10.0, 30.0, 34.0), None);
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
    paint_drop(&mut canvas, Rect::new(32.0, 32.0, 112.0, 112.0), None);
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
        406.0,
    )
    .iter()
    .enumerate()
    {
        t(
            &mut canvas,
            22.0,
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
        (22.0, 165.0, "View on GitHub ↗", false),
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
    paint_drop(&mut canvas, Rect::new(30.0, 26.0, 64.0, 64.0), None);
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
    draw_text(
        &mut canvas,
        36.0,
        292.0,
        26.0,
        hex_col(0xff5366),
        1.0,
        Face::SansSemiBold,
        "●",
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
        "Review in Leech ↗",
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
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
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
    let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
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
        paint_drop(&mut canvas, Rect::new(0.0, 0.0, 88.0, 101.0), Some(0.22));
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
    }
}
