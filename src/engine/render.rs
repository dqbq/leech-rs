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
use super::frames::{FrameCell, FrameOptions, layout_frames};
use super::material::{
    DEFAULT_TURN, GLASS_TINT, MaterialMode, Point, Rgba, Vessel, air_glow, dry_tint,
    extrude_polygon, face_shade, glass_stops, layer_projection, liquid_color, liquid_reach,
    point_in_polygon, sample_gradient, skin_color, skin_glow, stir_wave_y, wall_factor,
};
use super::scan::Disk;
use super::treemap::{Rect, squarify};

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
            let color = if !wet {
                glass
            } else if local_y < back {
                glass.plus(air_glow((back - local_y) as f32, small))
            } else if local_y < front {
                let across = ((local_y - back) / (front - back).max(0.5)) as f32;
                skin_color(across)
            } else {
                liquid.scaled(wall)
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
            // Growth starts from the bare background in every mode.
            let start = render_at_mode(&fixture(), spec, 0.0, mode);
            assert!(
                start
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| *px == BACKGROUND),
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
