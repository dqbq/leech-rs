//! The scripted `--render` visit, ported from upstream `shots.blood`
//! with the `App.act` guards from `app.blood` / `bulk.blood` /
//! `flow.blood` that the scripts exercise.
//!
//! Upstream renders a visit to a folder without a window: the scan
//! runs first and is played back from its batch tape, then a script
//! drives the app on a 60 fps clock — the default script (category,
//! size, layout, search, pick, locate, worktrees, with a hover trace
//! across the largest match), the `intro` script (the default up to
//! frame 505, then bulk review without confirming a move, then the
//! 3D cutaway held while it turns), or the `flow` script (3D on,
//! turn, trace, 3D off). An unknown mode word runs the default
//! script, as upstream's mode match falls through to it. A render
//! never runs a job, so it cannot change the disk.
//!
//! Deviations in this port, stated plainly:
//! - Nodes are addressed by path, not upstream's node IDs; the tree
//!   here has no stable IDs. Results are item indexes, as upstream.
//! - Frames paint the full-window shot layout at 2x through
//!   [`super::render::render_shot`] (focus-correct: the shot is taken
//!   of a view disk rooted at the focus folder), with the visit state
//!   applied as overlays: non-matching tiles dimmed while matches-only
//!   is on, the search query and layout pills repainted, hover /
//!   picked / bulk outlines, the review panel, and a cutaway chip.
//!   `render_shot` itself is not parameterized by filter state, so the
//!   sidebar list and category bars still show the unfiltered focus
//!   totals under those overlays, matches-only does not re-lay the map
//!   out around matched tiles only, and the cutaway turn/spread and
//!   liquid splash/wave animation are tracked in state but not
//!   painted — the 3D shot keeps its fixed turn. That is the exact
//!   remaining gap; closing it means parameterizing the shot painter
//!   by [`VisitState`].
//! - Scan playback replays progress snapshots of the scan (partial
//!   disks as top-level folders land), not upstream's per-batch tape;
//!   see `render_scan` in `main.rs`.

use std::path::{Path, PathBuf};

use super::classify::{KINDS, Kind};
use super::filter::Filter;
use super::format::size_text;
use super::frames::{FrameCell, FrameOptions, hit_test, layout_frames};
use super::inspect::item_title;
use super::material::{
    BONE_HEX, DEFAULT_TURN, FRESH_HEX, LIFTED_HEX, PILL_ON_HEX, SEARCH_BORDER_HEX, SOLID_HEX,
};
use super::render::{Frame, FrameSpec, render_shot};
use super::scan::{Disk, Node, summarize_items};
use super::trash::can_trash;
use super::treemap::Rect;
use crate::fonts::{Face, draw as draw_glyphs, fit};

/// Which scripted visit `--render` plays. `intro` and `flow` are the
/// upstream mode words; everything else, unknown words included,
/// runs the default script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisitScript {
    Default,
    Intro,
    Flow,
}

/// Parse the `--render` MODE word into a script. Unknown words run
/// the default script, as upstream.
pub fn parse_visit_script(arg: &str) -> VisitScript {
    match arg {
        "intro" => VisitScript::Intro,
        "flow" => VisitScript::Flow,
        _ => VisitScript::Default,
    }
}

/// The actions the scripts take, mirroring the upstream `Msg` cases
/// they use. Paths stand in for upstream node IDs.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Category(Kind),
    Size(usize),
    Layout(bool),
    ResetFilters,
    Search(String),
    Pick(PathBuf),
    Locate,
    Go(PathBuf),
    Trees(bool),
    Hover { x: f64, y: f64 },
    Leave,
    ToggleFolder(PathBuf),
    ReviewBulk,
    ClearBulk,
    ThreeD(bool),
    Trace(PathBuf),
}

/// Map area of the full-window shot layout, in logical points. Kept
/// in step with `render_shot` (pad 16, top 100, panel 340, foot 40).
pub const MAP_RECT: Rect = Rect {
    x: 16.0,
    y: 100.0,
    w: 1084.0,
    h: 760.0,
};

/// The visit state: the slice of upstream `App` the scripts drive.
#[derive(Debug, Clone)]
pub struct VisitState {
    pub script: VisitScript,
    pub filter: Filter,
    /// Show only matched tiles (upstream `matches_only`).
    pub matches_only: bool,
    /// The folder on the map.
    pub focus: PathBuf,
    pub picked: Option<PathBuf>,
    pub hover: Option<PathBuf>,
    /// Last pointer position, map-local logical points.
    pub mouse: Option<(f64, f64)>,
    /// Bulk-selected item paths (upstream `Bulk.nodes`).
    pub bulk: Vec<PathBuf>,
    pub bulk_review: bool,
    /// The 3D cutaway is open (upstream `flow.open`).
    pub flow_open: bool,
    /// Cutaway turn, driven directly by the intro/flow scripts.
    pub flow_turn: f64,
    /// The traced file in the cutaway (upstream `flow.pinned`).
    pub flow_pinned: Option<PathBuf>,
    /// Largest traceable files (upstream `flow.files`).
    pub flow_files: Vec<PathBuf>,
    /// Matched item indexes into `disk.items`, size order.
    pub results: Vec<usize>,
    /// The scan tape is still playing; most actions refuse, as
    /// upstream `App.act` refuses while `reading`.
    pub reading: bool,
    /// Seconds since the epoch, for age filtering.
    pub now: u64,
}

impl VisitState {
    pub fn new(disk: &Disk, script: VisitScript, now: u64) -> Self {
        let mut state = VisitState {
            script,
            filter: Filter::default(),
            matches_only: false,
            focus: disk.root.path.clone(),
            picked: None,
            hover: None,
            mouse: None,
            bulk: Vec::new(),
            bulk_review: false,
            flow_open: false,
            flow_turn: DEFAULT_TURN,
            flow_pinned: None,
            flow_files: Vec::new(),
            results: Vec::new(),
            reading: false,
            now,
        };
        state.refilter(disk);
        state
    }

    /// Recompute matched results under the focus (upstream
    /// `refilter` + `collect_results`, size order kept).
    fn refilter(&mut self, disk: &Disk) {
        let mut results: Vec<usize> = disk
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                self.filter
                    .item_matches(item, &self.focus, &disk.root.path, self.now)
            })
            .map(|(index, _)| index)
            .collect();
        if self.filter.trees {
            // A worktree nested inside a matched worktree is covered
            // by it (upstream `Disk.covered`).
            let mut kept: Vec<usize> = Vec::new();
            for index in results {
                let path = &disk.items[index].path;
                if !kept
                    .iter()
                    .any(|parent| path.starts_with(&disk.items[*parent].path))
                {
                    kept.push(index);
                }
            }
            results = kept;
        }
        self.results = results;
    }

    /// Upstream `filter_changed`: selection and hover drop, results
    /// recompute. The map re-layout is the painter's business.
    fn filter_changed(&mut self, disk: &Disk) {
        self.picked = None;
        self.hover = None;
        self.mouse = None;
        self.refilter(disk);
    }

    /// Move the map to `path` (upstream `App.go`, minus the zoom
    /// animation): inspecting a matched cache shows its children at
    /// full size, so matches-only drops.
    fn go(&mut self, disk: &Disk, path: PathBuf) {
        if path == self.focus {
            return;
        }
        if disk.items.iter().any(|item| item.path == path) && !self.filter.trees {
            self.matches_only = false;
        }
        self.focus = path;
        if !self.reading {
            self.refilter(disk);
        }
    }

    /// Largest traceable files under the focus, or inside matched
    /// items while matches-only is on (upstream `largest_files`:
    /// individual files of at least 1 MB, five at most, largest
    /// first).
    fn refresh_flow(&mut self, disk: &Disk) {
        if !self.flow_open {
            return;
        }
        if !self.reading {
            let mut files: Vec<(u64, PathBuf)> = Vec::new();
            let roots: Vec<&Node> = if self.matches_only {
                self.results
                    .iter()
                    .filter_map(|index| find_node(&disk.root, &disk.items[*index].path))
                    .collect()
            } else {
                find_node(&disk.root, &self.focus).into_iter().collect()
            };
            for root in roots {
                collect_large_files(root, &mut files);
            }
            files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            files.dedup_by(|a, b| a.1 == b.1);
            files.truncate(5);
            self.flow_files = files.into_iter().map(|(_, path)| path).collect();
            if self
                .flow_pinned
                .as_ref()
                .is_none_or(|pinned| !self.flow_files.contains(pinned))
            {
                self.flow_pinned = self.flow_files.first().cloned();
            }
        }
    }

    /// Apply one action with upstream `App.act` guards. A render is
    /// never busy and never has a pending bulk move, so those guards
    /// are vacuous here; the review and bulk-clearing tables are not.
    pub fn act(&mut self, disk: &Disk, action: Action) {
        // With a bulk selection standing, only the selection's own
        // actions keep it; anything else clears it first (upstream
        // bulk table in `App.act`).
        if !self.bulk.is_empty()
            && !matches!(
                action,
                Action::ToggleFolder(_)
                    | Action::ReviewBulk
                    | Action::ClearBulk
                    | Action::Hover { .. }
                    | Action::Leave
            )
        {
            self.bulk.clear();
            self.bulk_review = false;
        }
        match action {
            Action::Category(kind) => {
                if self.filter.trees || self.reading {
                    return;
                }
                self.filter.toggle_kind(kind);
                self.matches_only = self.filter.active();
                self.filter_changed(disk);
            }
            Action::Size(index) => {
                if self.reading {
                    return;
                }
                self.filter.size_idx = index;
                self.matches_only = self.filter.active();
                self.filter_changed(disk);
            }
            Action::Layout(on) => {
                if self.reading || on == self.matches_only {
                    return;
                }
                self.matches_only = on;
                self.filter_changed(disk);
            }
            Action::ResetFilters => {
                if self.reading {
                    return;
                }
                self.filter = Filter::default();
                self.matches_only = false;
                self.filter_changed(disk);
            }
            Action::Search(query) => {
                if self.reading {
                    return;
                }
                self.filter.query = query;
                self.matches_only = self.filter.active();
                self.filter_changed(disk);
            }
            Action::Trees(on) => {
                if self.reading || self.filter.trees == on {
                    return;
                }
                self.filter.trees = on;
                self.filter.categories = 0;
                self.matches_only = self.filter.active();
                self.filter_changed(disk);
            }
            Action::Pick(path) => {
                if self.reading || !self.pickable(disk, &path) {
                    return;
                }
                self.picked = Some(path);
            }
            Action::Locate => {
                if let Some(picked) = self.picked.clone()
                    && let Some(parent) = picked.parent()
                    && find_node(&disk.root, parent).is_some()
                {
                    let parent = parent.to_path_buf();
                    self.go(disk, parent);
                }
            }
            Action::Go(path) => {
                self.picked = None;
                self.hover = None;
                self.mouse = None;
                self.flow_pinned = None;
                self.go(disk, path);
            }
            Action::Hover { x, y } => {
                self.mouse = Some((x, y));
                let cells = cells_for(disk, self);
                self.hover = hit_test(&cells, x, y)
                    .map(|index| &cells[index])
                    .filter(|cell| !cell.is_rest)
                    .map(|cell| cell.path.clone());
            }
            Action::Leave => {
                self.hover = None;
                self.mouse = None;
            }
            Action::ToggleFolder(path) => {
                // Upstream `toggle_folder`: never while reading, never
                // with a picked folder standing, only what can move.
                if self.reading || self.picked.is_some() {
                    return;
                }
                let Some(item) = disk.items.iter().find(|item| item.path == path) else {
                    return;
                };
                if !can_trash(item, &disk.root.path) {
                    return;
                }
                self.bulk_review = false;
                if let Some(at) = self.bulk.iter().position(|held| *held == path) {
                    self.bulk.remove(at);
                } else {
                    self.bulk.push(path);
                }
            }
            Action::ReviewBulk => {
                if self.reading || !self.can_review(disk) {
                    return;
                }
                if self.bulk.is_empty()
                    && let Some(picked) = self.picked.take()
                {
                    self.bulk.push(picked);
                }
                self.bulk_review = true;
            }
            Action::ClearBulk => {
                self.bulk.clear();
                self.bulk_review = false;
            }
            Action::ThreeD(on) => {
                if on == self.flow_open {
                    return;
                }
                self.flow_open = on;
                self.hover = None;
                self.mouse = None;
                if self.flow_open {
                    self.refresh_flow(disk);
                }
            }
            Action::Trace(path) => {
                if !self.flow_files.contains(&path) {
                    return;
                }
                self.flow_pinned = Some(path);
            }
        }
    }

    /// Whether `path` can be picked: upstream refuses a node with no
    /// matched bloat; here a matched item, or a folder holding bloat.
    fn pickable(&self, disk: &Disk, path: &Path) -> bool {
        if self
            .results
            .iter()
            .any(|index| disk.items[*index].path == path)
        {
            return true;
        }
        find_node(&disk.root, path).is_some_and(|node| node.bloat_bytes() > 0)
    }

    /// Upstream `can_review` for the selection the scripts build
    /// (suggested items only, never a manual selection).
    fn can_review(&self, disk: &Disk) -> bool {
        if self.bulk.is_empty() {
            return self.picked.as_ref().is_some_and(|picked| {
                disk.items
                    .iter()
                    .find(|item| &item.path == picked)
                    .is_some_and(|item| can_trash(item, &disk.root.path))
            });
        }
        self.bulk.iter().all(|path| {
            disk.items
                .iter()
                .find(|item| &item.path == path)
                .is_some_and(|item| can_trash(item, &disk.root.path))
        })
    }

    /// Advance the script one frame. `frame` counts frames after the
    /// scan tape ended, as upstream `frame - end`.
    pub fn advance_script(&mut self, disk: &Disk, frame: u64) {
        match self.script {
            VisitScript::Default => self.default_script(disk, frame),
            VisitScript::Intro => {
                if frame <= 505 {
                    self.default_script(disk, frame);
                } else {
                    self.intro_script(disk, frame);
                }
            }
            VisitScript::Flow => self.flow_script(disk, frame),
        }
    }

    /// Upstream `script` in `shots.blood`, timing for timing.
    fn default_script(&mut self, disk: &Disk, frame: u64) {
        match frame {
            150 => self.act(disk, Action::Category(top_kind(disk))),
            240 => self.act(disk, Action::Category(Kind::Rust)),
            330 => self.act(disk, Action::Size(1)),
            530 => self.act(disk, Action::Layout(false)),
            560 => self.act(disk, Action::ResetFilters),
            565 => self.act(disk, Action::Search("Archive".to_string())),
            650 => self.pick_first(disk),
            735 => self.act(disk, Action::Locate),
            900 => {
                let root = disk.root.path.clone();
                self.act(disk, Action::Go(root));
                self.act(disk, Action::ResetFilters);
            }
            940 => self.act(disk, Action::Trees(true)),
            995 => self.pick_first(disk),
            _ => {}
        }
        // Trace the surface of the largest visible match, then let
        // the wave settle.
        if (370..505).contains(&frame) {
            let cells = cells_for(disk, self);
            let best = cells
                .iter()
                .filter(|cell| !cell.is_group && cell.level() > 0.0)
                .max_by(|a, b| {
                    (a.rect.w * a.rect.h)
                        .partial_cmp(&(b.rect.w * b.rect.h))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            if let Some(cell) = best {
                let t = (frame - 370) as f64 / 135.0;
                let x =
                    cell.rect.x + cell.rect.w * (0.50 - 0.42 * (t * std::f64::consts::TAU).cos());
                let y = cell.rect.y
                    + air(cell.rect.h)
                    + 10.0
                    + 8.0 * (t * 2.0 * std::f64::consts::TAU).sin();
                self.act(disk, Action::Hover { x, y });
            }
        }
        if frame == 505 {
            self.act(disk, Action::Leave);
        }
    }

    /// Upstream `intro` after frame 505: review without confirming a
    /// move, then hold the unfolded map while it turns.
    fn intro_script(&mut self, disk: &Disk, frame: u64) {
        match frame {
            510 => self.act(disk, Action::ResetFilters),
            540 | 570 | 600 => {
                let index = ((frame - 540) / 30) as usize;
                if let Some(item) = self
                    .results
                    .get(index)
                    .map(|result| disk.items[*result].path.clone())
                {
                    self.act(disk, Action::ToggleFolder(item));
                }
            }
            636 => self.act(disk, Action::ReviewBulk),
            725 => self.act(disk, Action::ClearBulk),
            730 => self.act(disk, Action::ThreeD(true)),
            1000 | 1180 => {
                let index = if frame == 1000 { 2 } else { 0 };
                if let Some(file) = self.flow_files.get(index).cloned() {
                    self.act(disk, Action::Trace(file));
                }
            }
            _ => {}
        }
        if frame > 780 {
            let t = ((frame - 780) as f64 / 600.0).min(1.0);
            self.flow_turn = 0.06 + 0.31 * (t * std::f64::consts::TAU).cos();
        }
    }

    /// Upstream `flow` mode in `shots.blood`.
    fn flow_script(&mut self, disk: &Disk, frame: u64) {
        if frame == 55 {
            self.act(disk, Action::ThreeD(true));
        }
        if frame > 128 && frame < 245 {
            self.flow_turn =
                0.37 - 0.51 * ((frame - 128) as f64 * std::f64::consts::PI / 117.0).sin();
        }
        if frame == 228
            && let Some(file) = self.flow_files.get(1).cloned()
        {
            self.act(disk, Action::Trace(file));
        }
        if frame == 338 {
            self.act(disk, Action::ThreeD(false));
        }
    }

    fn pick_first(&mut self, disk: &Disk) {
        if let Some(path) = self
            .results
            .first()
            .map(|index| disk.items[*index].path.clone())
        {
            self.act(disk, Action::Pick(path));
        }
    }
}

/// The kind with the most bloat bytes (upstream `top_kind`, ties
/// keep the earlier kind, starting from Node).
pub fn top_kind(disk: &Disk) -> Kind {
    let mut best = Kind::Node;
    for kind in KINDS {
        if disk.sums[kind.index()].bytes > disk.sums[best.index()].bytes {
            best = kind;
        }
    }
    best
}

/// Upstream `air`: the empty headroom above a tile's liquid.
fn air(height: f64) -> f64 {
    if height < 30.0 {
        0.0
    } else {
        (height * 0.10).min(24.0)
    }
}

/// The node at `path` in the tree, when it is there. Iterative:
/// deep trees must not overflow the caller's stack.
fn find_node<'a>(node: &'a Node, path: &Path) -> Option<&'a Node> {
    let mut stack: Vec<&Node> = vec![node];
    while let Some(node) = stack.pop() {
        if node.path == path {
            return Some(node);
        }
        stack.extend(node.children.iter());
    }
    None
}

fn collect_large_files(node: &Node, out: &mut Vec<(u64, PathBuf)>) {
    let mut stack: Vec<&Node> = vec![node];
    while let Some(node) = stack.pop() {
        for file in &node.loose {
            if file.bytes >= 1_000_000 {
                out.push((file.bytes, file.path.clone()));
            }
        }
        stack.extend(node.children.iter());
    }
}

/// Cells of the focus folder in map-local logical points, the same
/// layout the shot painter draws (detail layout in the cutaway).
fn cells_for(disk: &Disk, state: &VisitState) -> Vec<FrameCell> {
    let focus = find_node(&disk.root, &state.focus).unwrap_or(&disk.root);
    let options = if state.flow_open {
        FrameOptions::detail()
    } else {
        FrameOptions::default()
    };
    layout_frames(focus, Rect::new(0.0, 0.0, MAP_RECT.w, MAP_RECT.h), options)
}

/// A disk rooted at the focus folder, so `render_shot` paints the
/// folder on the map with its own totals and sidebar.
fn view_disk(disk: &Disk, focus: &Node) -> Disk {
    let mut view = disk.clone();
    view.root = focus.clone();
    view.files = focus.files;
    view.items.retain(|item| item.path.starts_with(&focus.path));
    view.linked_worktrees = view
        .items
        .iter()
        .filter(|item| item.kind == Kind::Tree)
        .count() as u64;
    // Same sums as the scan: zero-byte items excluded, worktrees
    // summed under their kind but never counted as bloat, nested
    // items counted once in the bloat total.
    view.bloat_bytes = summarize_items(&view.items, &mut view.sums);
    view
}

/// Paints visit frames, caching the full-window shot between frames
/// that share a focus, cutaway state and disk totals (the tape
/// snapshots change the totals as the scan grows).
#[derive(Default)]
pub struct VisitPainter {
    base: Option<(BaseKey, Vec<u8>)>,
}

#[derive(PartialEq)]
struct BaseKey {
    focus: PathBuf,
    flow_open: bool,
    root_bytes: u64,
    root_files: u64,
    focus_bytes: u64,
    items: usize,
    denied: u64,
}

impl VisitPainter {
    pub fn new() -> Self {
        VisitPainter::default()
    }

    /// One BGRA frame at the upstream 2880x1800 (1440x900 logical
    /// at 2x), full-window shot layout with the visit state applied.
    pub fn paint(&mut self, disk: &Disk, state: &VisitState, now: u64, scan_seconds: f64) -> Frame {
        let focus = find_node(&disk.root, &state.focus).unwrap_or(&disk.root);
        let key = BaseKey {
            focus: focus.path.clone(),
            flow_open: state.flow_open,
            root_bytes: disk.root.bytes,
            root_files: disk.root.files,
            focus_bytes: focus.bytes,
            items: disk.items.len(),
            denied: disk.denied,
        };
        if self.base.as_ref().is_none_or(|(held, _)| *held != key) {
            let view = view_disk(disk, focus);
            let (width, height, rgba) = render_shot(&view, state.flow_open, now, scan_seconds);
            self.base = Some((key, upscale_bgra(&rgba, width, height)));
        }
        let mut pixels = self.base.as_ref().expect("base just painted").1.clone();
        let cells = cells_for(disk, state);
        apply_overlays(&mut pixels, disk, state, &cells);
        Frame {
            pixels,
            cells: cells.len(),
        }
    }
}

/// How many cells the visit map is laid out from, without painting.
/// The render summary needs this even when no frame is written.
pub fn visit_cell_count(disk: &Disk, state: &VisitState) -> usize {
    cells_for(disk, state).len()
}

/// One visit frame without a painter cache (tests, one-off frames).
pub fn render_visit_frame(disk: &Disk, state: &VisitState, now: u64, scan_seconds: f64) -> Frame {
    VisitPainter::new().paint(disk, state, now, scan_seconds)
}

/// RGBA shot at 1x to BGRA at 2x, nearest neighbour: the shot
/// painter's own pixels, doubled, as upstream's 2x pixel size.
fn upscale_bgra(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let spec = FrameSpec::UPSTREAM;
    let mut out = vec![0u8; spec.byte_len()];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let at = (y * width as usize + x) * 4;
            let pixel = [rgba[at + 2], rgba[at + 1], rgba[at], 255];
            for dy in 0..2 {
                let row = (y * 2 + dy) * spec.width as usize * 4;
                for dx in 0..2 {
                    let to = row + (x * 2 + dx) * 4;
                    out[to..to + 4].copy_from_slice(&pixel);
                }
            }
        }
    }
    out
}

/// The visit state over the shot: dimming, search, pills, outlines,
/// review panel, cutaway and reading chips. Coordinates are logical
/// points; the canvas helpers scale to the 2x frame.
fn apply_overlays(pixels: &mut [u8], disk: &Disk, state: &VisitState, cells: &[FrameCell]) {
    if state.matches_only {
        let matched: Vec<&Path> = state
            .results
            .iter()
            .map(|index| disk.items[*index].path.as_path())
            .collect();
        for cell in cells {
            if cell.is_group {
                continue;
            }
            let keep = !cell.is_rest
                && matched
                    .iter()
                    .any(|path| path.starts_with(&cell.path) || cell.path.starts_with(path));
            if !keep {
                fill_rect(pixels, offset(cell.rect), 0x000000, 0.55);
            }
        }
    }
    // Search query over the placeholder pill.
    if !state.filter.query.is_empty() {
        let search = Rect::new(16.0, 60.0, 372.0, 32.0);
        fill_rect(pixels, search, SOLID_HEX, 1.0);
        stroke_rect(pixels, search, 1.0, SEARCH_BORDER_HEX, 1.0);
        let text = fit(Face::Sans, &state.filter.query, 13.0, 340.0);
        draw_text(pixels, 27.0, 69.5, 13.0, BONE_HEX, 0.95, Face::Sans, &text);
    }
    // Layout pills when matches-only is on (the shot paints All
    // files selected).
    if state.matches_only {
        let layout_box = Rect::new(MAP_RECT.x + MAP_RECT.w - 190.0, 60.0, 190.0, 32.0);
        fill_rect(pixels, layout_box, SOLID_HEX, 1.0);
        fill_rect(
            pixels,
            Rect::new(layout_box.x + 3.0, 63.0, 80.0, 26.0),
            LIFTED_HEX,
            1.0,
        );
        fill_rect(
            pixels,
            Rect::new(layout_box.x + 83.0, 63.0, 104.0, 26.0),
            PILL_ON_HEX,
            1.0,
        );
        draw_text(
            pixels,
            layout_box.x + 17.0,
            69.5,
            12.5,
            BONE_HEX,
            0.72,
            Face::SansMedium,
            "All files",
        );
        draw_text(
            pixels,
            layout_box.x + 95.0,
            69.5,
            12.5,
            BONE_HEX,
            0.95,
            Face::SansMedium,
            "Matches only",
        );
    }
    if state.filter.trees {
        let chip = Rect::new(1122.0, 100.0, 296.0, 34.0);
        fill_rect(pixels, chip, SOLID_HEX, 0.97);
        stroke_rect(pixels, chip, 1.0, SEARCH_BORDER_HEX, 1.0);
        draw_text(
            pixels,
            1134.0,
            109.0,
            14.0,
            BONE_HEX,
            0.95,
            Face::SansSemiBold,
            "Git worktrees",
        );
    }
    // Bulk, picked and hover outlines, in that order so hover wins.
    for path in &state.bulk {
        if let Some(cell) = cell_for(cells, path) {
            stroke_rect(pixels, offset(cell.rect), 2.0, FRESH_HEX, 0.95);
            fill_rect(
                pixels,
                Rect::new(
                    MAP_RECT.x + cell.rect.x,
                    MAP_RECT.y + cell.rect.y,
                    14.0,
                    14.0,
                ),
                FRESH_HEX,
                0.95,
            );
        }
    }
    if let Some(picked) = &state.picked
        && let Some(cell) = cell_for(cells, picked)
    {
        stroke_rect(pixels, offset(cell.rect), 2.5, FRESH_HEX, 1.0);
    }
    if let Some(hover) = &state.hover
        && let Some(cell) = cell_for(cells, hover)
    {
        stroke_rect(pixels, offset(cell.rect), 1.5, BONE_HEX, 0.9);
    }
    if let Some((x, y)) = state.mouse {
        fill_rect(
            pixels,
            Rect::new(MAP_RECT.x + x - 2.0, MAP_RECT.y + y - 2.0, 4.0, 4.0),
            BONE_HEX,
            0.9,
        );
    }
    if state.bulk_review {
        review_panel(pixels, disk, state);
    }
    if state.flow_open {
        let chip = Rect::new(16.0, 824.0, 560.0, 28.0);
        fill_rect(pixels, chip, SOLID_HEX, 0.92);
        stroke_rect(pixels, chip, 1.0, SEARCH_BORDER_HEX, 1.0);
        let label = match &state.flow_pinned {
            Some(pinned) => {
                let name = pinned
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("Tracing {name}")
            }
            None => "3D cutaway".to_string(),
        };
        let text = fit(Face::SansMedium, &label, 12.5, 530.0);
        draw_text(
            pixels,
            28.0,
            831.5,
            12.5,
            BONE_HEX,
            0.95,
            Face::SansMedium,
            &text,
        );
    }
    if state.reading {
        let chip = Rect::new(24.0, 108.0, 190.0, 26.0);
        fill_rect(pixels, chip, SOLID_HEX, 0.92);
        stroke_rect(pixels, chip, 1.0, SEARCH_BORDER_HEX, 1.0);
        draw_text(
            pixels,
            36.0,
            114.5,
            12.5,
            BONE_HEX,
            0.95,
            Face::SansMedium,
            "Reading the disk",
        );
    }
}

/// The review panel over the sidebar (upstream review screen, as an
/// overlay): what would move, and that a render moves nothing.
fn review_panel(pixels: &mut [u8], disk: &Disk, state: &VisitState) {
    let panel = Rect::new(1108.0, 92.0, 312.0, 776.0);
    fill_rect(pixels, panel, SOLID_HEX, 0.98);
    stroke_rect(pixels, panel, 1.0, SEARCH_BORDER_HEX, 1.0);
    draw_text(
        pixels,
        1124.0,
        108.0,
        21.0,
        BONE_HEX,
        1.0,
        Face::SansSemiBold,
        "Review cleanup",
    );
    let total: u64 = state
        .bulk
        .iter()
        .filter_map(|path| disk.items.iter().find(|item| &item.path == path))
        .map(|item| item.bytes)
        .fold(0u64, u64::saturating_add);
    draw_text(
        pixels,
        1124.0,
        140.0,
        15.0,
        BONE_HEX,
        0.8,
        Face::SansMedium,
        &format!("{} in {} folders", size_text(total), state.bulk.len()),
    );
    let mut y = 176.0;
    for path in state.bulk.iter().take(12) {
        if let Some(item) = disk.items.iter().find(|item| &item.path == path) {
            let title = fit(
                Face::SansMedium,
                &item_title(item, &disk.root.path),
                13.0,
                200.0,
            );
            draw_text(
                pixels,
                1124.0,
                y,
                13.0,
                BONE_HEX,
                0.92,
                Face::SansMedium,
                &title,
            );
            draw_text(
                pixels,
                1330.0,
                y,
                12.5,
                BONE_HEX,
                0.72,
                Face::SansMedium,
                &size_text(item.bytes),
            );
            y += 26.0;
        }
    }
    draw_text(
        pixels,
        1124.0,
        828.0,
        12.0,
        BONE_HEX,
        0.64,
        Face::Sans,
        "A render never moves anything.",
    );
}

fn cell_for<'a>(cells: &'a [FrameCell], path: &Path) -> Option<&'a FrameCell> {
    cells
        .iter()
        .find(|cell| cell.path == path || cell.deep_path == path)
}

fn offset(rect: Rect) -> Rect {
    Rect::new(MAP_RECT.x + rect.x, MAP_RECT.y + rect.y, rect.w, rect.h)
}

/// Blend one 2x-frame pixel towards an `0xRRGGBB` colour.
fn blend_px(pixels: &mut [u8], x: i32, y: i32, hex: u32, alpha: f32) {
    let spec = FrameSpec::UPSTREAM;
    if x < 0 || y < 0 || x >= spec.width as i32 || y >= spec.height as i32 {
        return;
    }
    let at = (y as usize * spec.width as usize + x as usize) * 4;
    let alpha = alpha.clamp(0.0, 1.0);
    // BGRA channel order against the hex colour's B, G, R.
    for (channel, shift) in [(0usize, 0u32), (1, 8), (2, 16)] {
        let under = f32::from(pixels[at + channel]);
        let over = ((hex >> shift) & 0xff) as f32;
        pixels[at + channel] = (under + (over - under) * alpha).round() as u8;
    }
    pixels[at + 3] = 255;
}

/// Fill a logical-point rect on the 2x frame.
fn fill_rect(pixels: &mut [u8], rect: Rect, hex: u32, alpha: f32) {
    let x0 = (rect.x * 2.0).floor() as i32;
    let y0 = (rect.y * 2.0).floor() as i32;
    let x1 = ((rect.x + rect.w) * 2.0).ceil() as i32;
    let y1 = ((rect.y + rect.h) * 2.0).ceil() as i32;
    for y in y0..y1 {
        for x in x0..x1 {
            blend_px(pixels, x, y, hex, alpha);
        }
    }
}

/// Stroke a logical-point rect with a logical-point width.
fn stroke_rect(pixels: &mut [u8], rect: Rect, width: f64, hex: u32, alpha: f32) {
    fill_rect(pixels, Rect::new(rect.x, rect.y, rect.w, width), hex, alpha);
    fill_rect(
        pixels,
        Rect::new(rect.x, rect.y + rect.h - width, rect.w, width),
        hex,
        alpha,
    );
    fill_rect(pixels, Rect::new(rect.x, rect.y, width, rect.h), hex, alpha);
    fill_rect(
        pixels,
        Rect::new(rect.x + rect.w - width, rect.y, width, rect.h),
        hex,
        alpha,
    );
}

/// Draw text at logical points on the 2x frame, cap top at `y`.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    pixels: &mut [u8],
    x: f64,
    y: f64,
    px: f64,
    hex: u32,
    alpha: f32,
    face: Face,
    text: &str,
) {
    draw_glyphs(
        face,
        x * 2.0,
        y * 2.0,
        px * 2.0,
        text,
        &mut |gx, gy, coverage| {
            blend_px(pixels, gx, gy, hex, alpha * coverage);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::scan::{EntryId, FileNode, Item, Sum};

    const NOW: u64 = 1_800_000_000;

    fn node(
        name: &str,
        path: &str,
        bytes: u64,
        category: Option<Kind>,
        children: Vec<Node>,
        loose: Vec<FileNode>,
    ) -> Node {
        Node {
            name: name.to_string(),
            path: PathBuf::from(path),
            bytes,
            files: children
                .iter()
                .map(|child| child.files)
                .fold(loose.len() as u64, u64::saturating_add),
            denied: false,
            incomplete: false,
            modified: NOW,
            newest: NOW,
            category,
            contains_checkout: false,
            protected: false,
            identity: EntryId {
                device: 1,
                ino: 1,
                seconds: NOW,
                nanos: 0,
            },
            marks: 0,
            is_project: category.is_none(),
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

    fn file(name: &str, path: &str, bytes: u64) -> FileNode {
        FileNode {
            name: name.to_string(),
            path: PathBuf::from(path),
            bytes,
            modified: NOW,
            identity: EntryId::default(),
        }
    }

    fn item(path: &str, kind: Kind, bytes: u64) -> Item {
        Item {
            path: PathBuf::from(path),
            name: Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            kind,
            bytes,
            newest: NOW,
            touched: NOW,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: EntryId {
                device: 1,
                ino: 2,
                seconds: NOW,
                nanos: 0,
            },
        }
    }

    /// /work with a Node project (30 MB), a Rust project (20 MB), an
    /// Archive cache (5 MB) and a linked worktree (8 MB).
    fn disk() -> Disk {
        let node_modules = node(
            "node_modules",
            "/work/app/node_modules",
            30_000_000,
            Some(Kind::Node),
            vec![],
            vec![file(
                "bundle.js",
                "/work/app/node_modules/bundle.js",
                4_000_000,
            )],
        );
        let app = node(
            "app",
            "/work/app",
            30_000_000,
            None,
            vec![node_modules],
            vec![],
        );
        let target = node(
            "target",
            "/work/proj/target",
            20_000_000,
            Some(Kind::Rust),
            vec![],
            vec![file("app", "/work/proj/target/app", 3_000_000)],
        );
        let proj = node("proj", "/work/proj", 20_000_000, None, vec![target], vec![]);
        let cache = node(
            "Archive-cache",
            "/work/docs/Archive-cache",
            5_000_000,
            Some(Kind::Caches),
            vec![],
            vec![file("data", "/work/docs/Archive-cache/data", 2_000_000)],
        );
        let docs = node("docs", "/work/docs", 5_000_000, None, vec![cache], vec![]);
        let wt = node("wt", "/work/wt", 8_000_000, None, vec![], vec![]);
        let root = node(
            "work",
            "/work",
            63_000_000,
            None,
            vec![app, proj, docs, wt],
            vec![],
        );
        let items = vec![
            item("/work/app/node_modules", Kind::Node, 30_000_000),
            item("/work/proj/target", Kind::Rust, 20_000_000),
            item("/work/wt", Kind::Tree, 8_000_000),
            item("/work/docs/Archive-cache", Kind::Caches, 5_000_000),
        ];
        let mut sums = [Sum::default(); 15];
        sums[Kind::Node.index()] = Sum {
            bytes: 30_000_000,
            count: 1,
        };
        sums[Kind::Rust.index()] = Sum {
            bytes: 20_000_000,
            count: 1,
        };
        sums[Kind::Caches.index()] = Sum {
            bytes: 5_000_000,
            count: 1,
        };
        Disk {
            root,
            files: 3,
            denied: 0,
            nodes: 8,
            items,
            sums,
            bloat_bytes: 55_000_000,
            linked_worktrees: 1,
            cancelled: false,
        }
    }

    fn run_to(state: &mut VisitState, disk: &Disk, from: u64, to: u64) {
        for frame in from..=to {
            state.advance_script(disk, frame);
        }
    }

    #[test]
    fn unknown_mode_runs_the_default_script() {
        assert_eq!(parse_visit_script(""), VisitScript::Default);
        assert_eq!(parse_visit_script("banana"), VisitScript::Default);
        assert_eq!(parse_visit_script("flat"), VisitScript::Default);
        assert_eq!(parse_visit_script("intro"), VisitScript::Intro);
        assert_eq!(parse_visit_script("flow"), VisitScript::Flow);
    }

    #[test]
    fn default_script_keyframes() {
        let disk = disk();
        assert_eq!(top_kind(&disk), Kind::Node);
        let mut state = VisitState::new(&disk, VisitScript::Default, NOW);
        assert_eq!(state.results.len(), 3, "worktree hidden outside trees mode");

        run_to(&mut state, &disk, 0, 150);
        assert!(state.filter.kind_selected(Kind::Node));
        assert!(state.matches_only);
        run_to(&mut state, &disk, 151, 240);
        assert!(state.filter.kind_selected(Kind::Node));
        assert!(state.filter.kind_selected(Kind::Rust));
        run_to(&mut state, &disk, 241, 330);
        assert_eq!(state.filter.size_idx, 1);

        // The hover trace runs 370..505 and leaves at 505.
        run_to(&mut state, &disk, 331, 400);
        assert!(state.mouse.is_some(), "hover trace at frame 400");
        assert!(state.hover.is_some());
        run_to(&mut state, &disk, 401, 505);
        assert_eq!(state.mouse, None);
        assert_eq!(state.hover, None);

        run_to(&mut state, &disk, 506, 530);
        assert!(!state.matches_only, "Layout(false) at 530");
        assert_eq!(state.filter.size_idx, 1, "the size filter itself stays");
        run_to(&mut state, &disk, 531, 565);
        assert_eq!(state.filter.query, "Archive");
        assert_eq!(state.results.len(), 1);
        run_to(&mut state, &disk, 566, 650);
        assert_eq!(
            state.picked,
            Some(PathBuf::from("/work/docs/Archive-cache"))
        );
        run_to(&mut state, &disk, 651, 735);
        assert_eq!(state.focus, PathBuf::from("/work/docs"), "Locate at 735");
        run_to(&mut state, &disk, 736, 900);
        assert_eq!(state.focus, PathBuf::from("/work"));
        assert_eq!(state.filter, Filter::default());
        assert!(!state.matches_only);
        run_to(&mut state, &disk, 901, 940);
        assert!(state.filter.trees);
        assert_eq!(state.results.len(), 1);
        run_to(&mut state, &disk, 941, 995);
        assert_eq!(state.picked, Some(PathBuf::from("/work/wt")));
    }

    #[cfg(not(windows))]
    #[test]
    fn intro_script_reviews_then_turns_the_cutaway() {
        let disk = disk();
        let mut state = VisitState::new(&disk, VisitScript::Intro, NOW);
        // The intro shares the default script through frame 505.
        run_to(&mut state, &disk, 0, 505);
        assert_eq!(state.filter.size_idx, 1);
        run_to(&mut state, &disk, 506, 600);
        assert_eq!(state.filter, Filter::default(), "ResetFilters at 510");
        assert_eq!(state.bulk.len(), 3, "toggles at 540/570/600");
        run_to(&mut state, &disk, 601, 636);
        assert!(state.bulk_review, "ReviewBulk at 636");
        run_to(&mut state, &disk, 637, 725);
        assert!(
            state.bulk.is_empty() && !state.bulk_review,
            "ClearBulk at 725"
        );
        run_to(&mut state, &disk, 726, 730);
        assert!(state.flow_open, "ThreeD(true) at 730");
        assert_eq!(state.flow_files.len(), 3);
        assert_eq!(
            state.flow_files[0],
            PathBuf::from("/work/app/node_modules/bundle.js")
        );
        run_to(&mut state, &disk, 731, 900);
        let want = 0.06 + 0.31 * (120.0f64 / 600.0 * std::f64::consts::TAU).cos();
        assert!(
            (state.flow_turn - want).abs() < 1e-9,
            "turn {}",
            state.flow_turn
        );
        run_to(&mut state, &disk, 901, 1000);
        assert_eq!(
            state.flow_pinned,
            Some(PathBuf::from("/work/docs/Archive-cache/data")),
            "Trace(files[2]) at 1000"
        );
        run_to(&mut state, &disk, 1001, 1180);
        assert_eq!(
            state.flow_pinned,
            Some(PathBuf::from("/work/app/node_modules/bundle.js")),
            "Trace(files[0]) at 1180"
        );
    }

    #[test]
    fn flow_script_turns_traces_and_closes() {
        let disk = disk();
        let mut state = VisitState::new(&disk, VisitScript::Flow, NOW);
        run_to(&mut state, &disk, 0, 54);
        assert!(!state.flow_open);
        run_to(&mut state, &disk, 55, 55);
        assert!(state.flow_open, "ThreeD(true) at 55");
        run_to(&mut state, &disk, 56, 186);
        let want = 0.37 - 0.51 * (58.0f64 * std::f64::consts::PI / 117.0).sin();
        assert!(
            (state.flow_turn - want).abs() < 1e-9,
            "turn {}",
            state.flow_turn
        );
        run_to(&mut state, &disk, 187, 228);
        assert_eq!(
            state.flow_pinned,
            Some(PathBuf::from("/work/proj/target/app")),
            "Trace(files[1]) at 228"
        );
        run_to(&mut state, &disk, 229, 338);
        assert!(!state.flow_open, "ThreeD(false) at 338");
    }

    #[test]
    fn act_guards_match_upstream() {
        let disk = disk();
        let mut state = VisitState::new(&disk, VisitScript::Default, NOW);
        // While reading, filter actions refuse.
        state.reading = true;
        state.act(&disk, Action::Search("Archive".to_string()));
        state.act(&disk, Action::Category(Kind::Node));
        state.act(&disk, Action::ResetFilters);
        assert_eq!(state.filter, Filter::default());
        state.reading = false;
        // Category refuses in trees mode; Layout refuses a no-op.
        state.act(&disk, Action::Trees(true));
        state.act(&disk, Action::Category(Kind::Node));
        assert_eq!(state.filter.categories, 0);
        state.act(&disk, Action::Trees(false));
        state.act(&disk, Action::Layout(false));
        assert!(!state.matches_only);
        // Pick refuses a folder with no bloat and an unknown path.
        state.act(&disk, Action::Pick(PathBuf::from("/work/wt")));
        assert_eq!(state.picked, None, "worktree not matched outside trees");
        state.act(&disk, Action::Pick(PathBuf::from("/work/nope")));
        assert_eq!(state.picked, None);
        // ToggleFolder refuses while a folder is picked.
        state.act(&disk, Action::Pick(PathBuf::from("/work/proj/target")));
        assert!(state.picked.is_some());
        state.act(
            &disk,
            Action::ToggleFolder(PathBuf::from("/work/app/node_modules")),
        );
        assert!(state.bulk.is_empty());
        // Trace refuses a file outside the flow list.
        state.act(&disk, Action::Trace(PathBuf::from("/work/proj/target/app")));
        assert_eq!(state.flow_pinned, None);
    }

    #[cfg(not(windows))]
    #[test]
    fn bulk_selection_clears_on_other_actions() {
        let disk = disk();
        let mut state = VisitState::new(&disk, VisitScript::Default, NOW);
        state.act(
            &disk,
            Action::ToggleFolder(PathBuf::from("/work/app/node_modules")),
        );
        assert_eq!(state.bulk.len(), 1);
        // Hover keeps the selection; a category change clears it.
        state.act(&disk, Action::Hover { x: 10.0, y: 10.0 });
        assert_eq!(state.bulk.len(), 1);
        state.act(&disk, Action::Category(Kind::Rust));
        assert!(state.bulk.is_empty());
        assert!(!state.bulk_review);
    }

    #[test]
    fn visit_frames_paint_the_full_window_at_2x() {
        let disk = disk();
        let state = VisitState::new(&disk, VisitScript::Default, NOW);
        let frame = render_visit_frame(&disk, &state, NOW, 1.0);
        assert_eq!(frame.pixels.len(), FrameSpec::UPSTREAM.byte_len());
        assert!(frame.cells > 0);
        // A searched, picked state paints differently from the plain
        // visit, and the cutaway differently again.
        let mut searched = state.clone();
        searched.act(&disk, Action::Search("Archive".to_string()));
        searched.act(
            &disk,
            Action::Pick(PathBuf::from("/work/docs/Archive-cache")),
        );
        let searched_frame = render_visit_frame(&disk, &searched, NOW, 1.0);
        assert_ne!(searched_frame.pixels, frame.pixels);
        let mut cutaway = state.clone();
        cutaway.act(&disk, Action::ThreeD(true));
        let cutaway_frame = render_visit_frame(&disk, &cutaway, NOW, 1.0);
        assert_ne!(cutaway_frame.pixels, frame.pixels);
    }
}
