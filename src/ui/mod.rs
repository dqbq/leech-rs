//! GPUI window: header, search/filters toolbar, treemap canvas,
//! inspector sidebar, cleanup list and review. All scan, classify,
//! filter and selection logic lives in `crate::engine`; desktop
//! actions in `crate::platform`.
//!
//! The map is the nested frame layout (`engine::frames`) painted
//! in one of three materials (`engine::material`): flat tiles,
//! liquid vessels, or the layered 3D cutaway. GPUI has no custom
//! shaders or backdrop blur, so liquid/3D are CPU approximations
//! built from gradient quads and filled paths, as in `--render`.
//! Matches-only keeps the old flat tile weighting (matched bytes
//! per direct child), which the frame layout cannot express.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Background, Bounds, ClipboardItem, Context, Div, ElementId, ExternalPaths,
    FocusHandle, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PathBuilder, Pixels, Point, QuitMode, Render, SharedString, Stateful, TextAlign, TextRun,
    Window, WindowBounds, WindowOptions, canvas, div, fill, linear_color_stop, linear_gradient,
    point, px, rgb, size,
};

use crate::engine::classify::{KINDS, Kind};
use crate::engine::cleanup::{Selection, SortOrder, page_count, page_slice, sort_items};
use crate::engine::filter::{AGE_LABELS, Filter, SIZE_LABELS};
use crate::engine::flow::{LiquidMotion, SpreadMotion, TileMotion};
use crate::engine::format::{age_text, count_text, size_text};
use crate::engine::frames::{FrameCell, FrameOptions, hit_test, layout_frames};
use crate::engine::inspect::{Inspect, inspect_file, inspect_item, inspect_node, item_title};
use crate::engine::material::{
    BoxFaces, DEFAULT_TURN, FaceKind, GLASS_TINT, MaterialMode, Point as MatPoint, Rgba, Vessel,
    clamp_turn, dry_tint, extrude_polygon, face_shade, glass_stops, hit_test_boxes,
    layer_projection, liquid_color, liquid_reach, skin_color, skin_glow, stir_wave_y, wave_y,
};
use crate::engine::scan::{Disk, Node, ProgressFn, scan_with};
use crate::engine::trash::{
    ManualItem, ManualNode, can_trash, manual_selection_conflicts, manual_trash_eligibility,
    move_manual_selection, move_selection, trash_block_reason,
};
use crate::engine::treemap::{Rect, squarify};
use crate::engine::updates::{
    CURRENT_VERSION, SystemReleaseSource, UpdatePanel, UpdateStatus, check_latest,
    load_default_cache, now_unix as update_now_unix, panel as update_panel, record_check,
    save_default_cache, should_check, should_notify,
};
use crate::engine::worktrees::{Review, SystemGh, SystemGit, review_tree_online};
use crate::volumes::{Space, Volume, list_volumes, space_of, validate_mount};

const HEADER_H: f32 = 64.0;
const TOOLBAR_H: f32 = 104.0;
const VOLUMES_H: f32 = 36.0;
const FOOTER_H: f32 = 30.0;
const SIDEBAR_W: f32 = 300.0;
const MAX_TILES: usize = 160;
/// Smallest tile area worth drawing, square points (upstream MIN_AREA).
const MIN_TILE_AREA: f64 = 70.0;
const PAGE_SIZE: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Map,
    Cleanup,
    Review,
}

#[derive(Clone)]
enum TileTarget {
    Dir(PathBuf),
    File(String, PathBuf, u64, u64),
    Rest,
}

#[derive(Clone)]
struct Tile {
    selected: bool,
    rect: Rect,
    label: String,
    bytes: u64,
    color: Hsla,
    /// Base colour as `0xRRGGBB`, for liquid/3D shading.
    hex: u32,
    target: TileTarget,
    hover: String,
    /// Frame nesting depth (0 for the shown folder's parts).
    depth: u32,
    /// A folder frame around its own cells (paint head, not fill).
    is_group: bool,
    /// Title band height in points; 0 without a head.
    head_height: f64,
    /// Cleanup kind when this folder is a cleanup item.
    kind: Option<Kind>,
    /// Bloat share `0.0..=1.0`: the liquid level (spring-animated).
    level: f64,
    /// Wave amplitudes / stir from the liquid motion, for the
    /// vessel surface. Zero at rest.
    wave: [f64; 3],
    stir: f64,
    /// Overall opacity: filter dimming times the fade-in.
    alpha: f32,
    /// Fade-in progress, `0.0..=1.0`.
    seen: f64,
    /// Folder a double-click enters (the deep end of a collapsed
    /// chain); the inspect target stays the outermost folder.
    enter_path: Option<PathBuf>,
    /// Extruded faces in the 3D cutaway; `None` in flat/liquid.
    faces: Option<BoxFaces>,
}

impl Tile {
    fn path(&self) -> Option<&Path> {
        match &self.target {
            TileTarget::Dir(path) => Some(path),
            TileTarget::File(_, path, _, _) => Some(path),
            TileTarget::Rest => None,
        }
    }
}

/// A 3D drag-to-turn in progress. The click that started it is
/// held back until mouse-up: under the 4pt threshold it still
/// selects, past it the drag turns the cutaway instead.
struct TurnDrag {
    start_x: f32,
    start_turn: f64,
    moved: bool,
    pending: Option<(Tile, usize)>,
}

pub struct LeechView {
    root_path: PathBuf,
    disk: Option<Arc<Disk>>,
    scanning: bool,
    scan_gen: u64,
    cancel: Arc<AtomicBool>,
    /// Child folder paths from the root to the folder being shown.
    /// Paths, not indices: live scan snapshots re-sort children.
    stack: Vec<PathBuf>,
    tiles: Vec<Tile>,
    filter: Filter,
    matches_only: bool,
    search_focused: bool,
    inspect: Option<Inspect>,
    hover: Option<String>,
    view: View,
    selection: Selection,
    sort: SortOrder,
    page: usize,
    show_volumes: bool,
    volumes: Vec<Volume>,
    /// Free/total of the volume holding the scan root.
    space: Space,
    /// Transient status line (trash result, mount error…).
    note: Option<String>,
    /// Review screen: first Trash press arms, second moves.
    armed: bool,
    busy: bool,
    /// Last worktree check (local + GitHub), keyed by path.
    review: Option<(PathBuf, Review)>,
    checking: bool,
    /// Ctrl/Cmd-click manual cleanup selection (personal folders).
    manual: Vec<ManualItem>,
    /// Delete pressed once with a manual selection: press again.
    manual_armed: bool,
    /// Updates panel state; None until first check completes.
    update: Option<UpdatePanel>,
    update_checking: bool,
    /// Right-click context menu: (x, y, path, is_dir).
    menu: Option<(f32, f32, PathBuf, bool)>,
    /// Map material: flat tiles, liquid vessels, 3D cutaway.
    mode: MaterialMode,
    /// 3D spread animation (0 flat, 1 fully layered).
    spread: SpreadMotion,
    /// 3D turn, clamped to `-0.5..=0.5`.
    turn: f64,
    /// Frame cells behind `tiles`, for `frames::hit_test`.
    /// Empty in matches-only, which keeps the old tile list.
    cells: Vec<FrameCell>,
    /// Per-tile glide/fade state, keyed by path.
    tile_motion: HashMap<PathBuf, TileMotion>,
    /// Per-vessel liquid spring state, keyed by path.
    liquid_motion: HashMap<PathBuf, LiquidMotion>,
    /// Last animation frame instant, for `dt`.
    last_frame: Option<Instant>,
    /// A folder drag is hovering the map (drop highlight).
    drop_hover: bool,
    /// 3D drag-to-turn in progress.
    turn_drag: Option<TurnDrag>,
    focus_handle: FocusHandle,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn button(id: impl Into<ElementId>, label: String, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .bg(if active { rgb(0x7f1d1d) } else { rgb(0x334155) })
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x475569)))
        .child(label)
}

impl LeechView {
    fn new(root_path: PathBuf, cx: &mut Context<Self>) -> Self {
        let space = space_of(&root_path);
        let mut view = Self {
            root_path,
            disk: None,
            scanning: false,
            scan_gen: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            stack: Vec::new(),
            tiles: Vec::new(),
            filter: Filter::default(),
            matches_only: false,
            search_focused: false,
            inspect: None,
            hover: None,
            view: View::Map,
            selection: Selection::default(),
            sort: SortOrder::Largest,
            page: 0,
            show_volumes: false,
            volumes: Vec::new(),
            space,
            note: None,
            armed: false,
            busy: false,
            review: None,
            checking: false,
            manual: Vec::new(),
            manual_armed: false,
            update: None,
            update_checking: false,
            menu: None,
            mode: MaterialMode::Flat,
            spread: SpreadMotion::default(),
            turn: DEFAULT_TURN,
            cells: Vec::new(),
            tile_motion: HashMap::new(),
            liquid_motion: HashMap::new(),
            last_frame: None,
            drop_hover: false,
            turn_drag: None,
            focus_handle: cx.focus_handle(),
        };
        view.start_scan(cx);
        view.check_updates(false, cx);
        view
    }

    /// Start a scan of the current root, cancelling any scan in
    /// flight. Partial snapshots redraw the map while it runs.
    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.scan_gen += 1;
        let generation = self.scan_gen;
        self.scanning = true;
        self.hover = None;

        let slot: Arc<Mutex<Option<Disk>>> = Arc::new(Mutex::new(None));
        let done = Arc::new(AtomicBool::new(false));
        let root = self.root_path.clone();
        let thread_slot = slot.clone();
        let thread_done = done.clone();
        std::thread::spawn(move || {
            let progress_slot = thread_slot.clone();
            let progress: ProgressFn = Arc::new(move |disk: Disk| {
                if let Ok(mut slot) = progress_slot.lock() {
                    *slot = Some(disk);
                }
            });
            let disk = scan_with(&root, cancel, Some(progress));
            if let Ok(mut slot) = thread_slot.lock() {
                *slot = Some(disk);
            }
            thread_done.store(true, Ordering::Relaxed);
        });

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let snapshot = slot.lock().ok().and_then(|mut slot| slot.take());
                let finished = done.load(Ordering::Relaxed);
                if snapshot.is_none() && !finished {
                    continue;
                }
                let alive = this.update(cx, |this, cx| {
                    if this.scan_gen == generation {
                        if let Some(disk) = snapshot {
                            this.disk = Some(Arc::new(disk));
                        }
                        if finished {
                            this.scanning = false;
                            if let Some(disk) = &this.disk {
                                this.selection.retain_existing(&disk.items);
                            }
                        }
                        cx.notify();
                    }
                });
                if finished || alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn set_root(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.space = space_of(&path);
        self.root_path = path;
        self.note = None;
        self.armed = false;
        self.review = None;
        self.stack.clear();
        self.inspect = None;
        self.manual.clear();
        self.manual_armed = false;
        self.menu = None;
        self.selection.clear();
        self.filter.reset();
        self.matches_only = false;
        self.page = 0;
        self.view = View::Map;
        self.show_volumes = false;
        self.disk = None;
        self.tiles.clear();
        self.cells.clear();
        self.tile_motion.clear();
        self.liquid_motion.clear();
        self.drop_hover = false;
        self.turn_drag = None;
        self.start_scan(cx);
        cx.notify();
    }

    fn current<'a>(&self, disk: &'a Disk) -> &'a Node {
        let mut node = &disk.root;
        for path in &self.stack {
            match node.children.iter().find(|child| &child.path == path) {
                Some(child) => node = child,
                None => break,
            }
        }
        node
    }

    fn enter_path(&mut self, path: &Path) {
        if let Ok(relative) = path.strip_prefix(&self.root_path) {
            let mut stack = Vec::new();
            let mut at = self.root_path.clone();
            for part in relative.components() {
                at.push(part);
                stack.push(at.clone());
            }
            self.stack = stack;
            self.inspect = None;
            self.hover = None;
            self.page = 0;
        }
    }

    /// Upstream: changing search/size/age/category turns Matches
    /// only on while a filter is active, and a new search drops the
    /// cleanup selection.
    fn filter_changed(&mut self) {
        self.matches_only = self.filter.active();
        self.page = 0;
        self.selection.clear();
        self.armed = false;
    }

    /// Move the reviewed selection to Trash. The whole selection is
    /// revalidated before the first move (upstream `move_selection`);
    /// per-item results land in the footer note, then a rescan.
    fn move_to_trash(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.scanning {
            return;
        }
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let items: Vec<crate::engine::scan::Item> = self
            .selection
            .selected_items(&disk.items)
            .into_iter()
            .cloned()
            .collect();
        if items.is_empty() {
            return;
        }
        self.busy = true;
        self.armed = false;
        self.note = Some("Moving to Trash…".to_string());
        let root = disk.root.path.clone();
        cx.spawn(async move |this, cx| {
            let outcomes = cx
                .background_spawn(async move {
                    let refs: Vec<&crate::engine::scan::Item> = items.iter().collect();
                    let home = crate::platform::home_dir()
                        .unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
                    #[cfg(target_os = "linux")]
                    let extra = crate::engine::classify::linux_extra_roots();
                    #[cfg(not(target_os = "linux"))]
                    let extra: Vec<PathBuf> = Vec::new();
                    move_selection(&refs, &root, &home, &extra, &crate::platform::SystemTrash)
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                let moved: u64 = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_ok())
                    .map(|outcome| outcome.bytes)
                    .sum();
                let failed = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_err())
                    .count();
                this.note = Some(if failed == 0 {
                    format!("{} moved to Trash.", size_text(moved))
                } else if moved == 0 {
                    outcomes
                        .first()
                        .and_then(|outcome| outcome.result.as_ref().err().cloned())
                        .unwrap_or_else(|| "Nothing moved.".to_string())
                } else {
                    format!("{} moved · {failed} failed.", size_text(moved))
                });
                this.selection.clear();
                this.view = View::Cleanup;
                this.space = space_of(&this.root_path);
                this.start_scan(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Worktree check for the inspected linked worktree: local
    /// branch/dirty/ahead-behind from cached refs (never fetches)
    /// plus the optional GitHub PR leg via `gh` (upstream online
    /// review). Read-only; nothing is fetched, pushed or removed.
    fn check_worktree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        let check_path = path.clone();
        cx.spawn(async move |this, cx| {
            let review = cx
                .background_spawn(
                    async move { review_tree_online(&check_path, &SystemGit, &SystemGh) },
                )
                .await;
            this.update(cx, |this, cx| {
                this.checking = false;
                this.review = Some((path, review));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Ancestor chain root-first down to `parent`, for
    /// manual-selection eligibility. Nested frame tiles sit below
    /// the shown folder, so the chain must reach the tile's own
    /// parent, not just the folder being shown.
    fn ancestor_chain_to<'a>(&self, disk: &'a Disk, parent: &Path) -> Vec<&'a Node> {
        let mut chain = vec![&disk.root];
        let mut node = &disk.root;
        while node.path != parent {
            match node
                .children
                .iter()
                .find(|child| parent.starts_with(&child.path))
            {
                Some(child) => {
                    chain.push(child);
                    node = child;
                }
                None => break,
            }
        }
        chain
    }

    /// Ctrl/Cmd-click: toggle a tile in the manual cleanup
    /// selection. Eligibility and disjointness are engine rules;
    /// the hint text is upstream's.
    fn toggle_manual(&mut self, tile: &Tile) {
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let path = match &tile.target {
            TileTarget::Dir(path) => path.clone(),
            TileTarget::File(_, path, _, _) => path.clone(),
            TileTarget::Rest => return,
        };
        if let Some(index) = self.manual.iter().position(|item| item.path == path) {
            self.manual.remove(index);
            self.manual_armed = false;
            self.note = Some(self.manual_note());
            return;
        }
        if manual_selection_conflicts(&self.manual, &path) {
            self.note = Some("Select the folder or its contents.".to_string());
            return;
        }
        let parent = path.parent().unwrap_or(&disk.root.path).to_path_buf();
        let ancestors = self.ancestor_chain_to(&disk, &parent);
        let focus = self.current(&disk).path.clone();
        let home =
            crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
        let result = match &tile.target {
            TileTarget::Dir(_) => find_node(&disk.root, &path).map(|node| {
                manual_trash_eligibility(
                    ManualNode::Folder(node),
                    &ancestors,
                    &disk.root.path,
                    &focus,
                    &home,
                )
            }),
            TileTarget::File(_, _, _, _) => find_node(&disk.root, &parent)
                .and_then(|node| node.loose.iter().find(|file| file.path == path))
                .map(|file| {
                    manual_trash_eligibility(
                        ManualNode::File(file),
                        &ancestors,
                        &disk.root.path,
                        &focus,
                        &home,
                    )
                }),
            TileTarget::Rest => None,
        };
        match result {
            Some(Ok(item)) => {
                self.manual.push(item);
                self.manual_armed = false;
                self.note = Some(self.manual_note());
            }
            Some(Err(hint)) => self.note = Some(hint.to_string()),
            None => {}
        }
    }

    fn manual_note(&self) -> String {
        if self.manual.is_empty() {
            "Manual selection cleared.".to_string()
        } else {
            format!(
                "{} manually selected · {} · Delete moves to Trash",
                count_text(self.manual.len() as u64),
                size_text(self.manual.iter().map(|item| item.bytes).sum())
            )
        }
    }

    /// Delete key with a manual selection: first press arms with
    /// the exact total, second press moves (whole selection
    /// revalidated engine-side before the first move).
    fn delete_manual(&mut self, cx: &mut Context<Self>) {
        if self.manual.is_empty() || self.busy || self.scanning {
            return;
        }
        if !self.manual_armed {
            self.manual_armed = true;
            self.note = Some(format!(
                "Press Delete again to move {} · {} to the Trash. Nothing is emptied.",
                count_text(self.manual.len() as u64),
                size_text(self.manual.iter().map(|item| item.bytes).sum::<u64>())
            ));
            cx.notify();
            return;
        }
        self.manual_armed = false;
        self.busy = true;
        self.note = Some("Moving to Trash…".to_string());
        let items = std::mem::take(&mut self.manual);
        cx.spawn(async move |this, cx| {
            let outcomes = cx
                .background_spawn(async move {
                    let home = crate::platform::home_dir()
                        .unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
                    #[cfg(target_os = "linux")]
                    let extra = crate::engine::classify::linux_extra_roots();
                    #[cfg(not(target_os = "linux"))]
                    let extra: Vec<PathBuf> = Vec::new();
                    move_manual_selection(&items, &home, &extra, &crate::platform::SystemTrash)
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                let moved: u64 = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_ok())
                    .map(|outcome| outcome.bytes)
                    .sum();
                let failed = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_err())
                    .count();
                this.note = Some(if failed == 0 {
                    format!("{} moved to Trash.", size_text(moved))
                } else if moved == 0 {
                    outcomes
                        .first()
                        .and_then(|outcome| outcome.result.as_ref().err().cloned())
                        .unwrap_or_else(|| "Nothing moved.".to_string())
                } else {
                    format!("{} moved · {failed} failed.", size_text(moved))
                });
                this.space = space_of(&this.root_path);
                this.start_scan(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Check for updates (throttled to once a day unless forced by
    /// the header button). Offline failure is a quiet panel, never
    /// a blocker. Runs off the window thread.
    fn check_updates(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.update_checking {
            return;
        }
        if !force {
            let cache = load_default_cache();
            if !should_check(cache.last_check_unix, update_now_unix()) {
                return;
            }
        }
        self.update_checking = true;
        self.update = Some(update_panel(&UpdateStatus::Checking, CURRENT_VERSION));
        cx.spawn(async move |this, cx| {
            let (check, notify) = cx
                .background_spawn(async move {
                    let result = check_latest(&SystemReleaseSource);
                    let mut cache = load_default_cache();
                    let notify = match &result.status {
                        UpdateStatus::Available(release) => {
                            should_notify(&cache, release, CURRENT_VERSION)
                        }
                        _ => true,
                    };
                    record_check(&mut cache, &result);
                    save_default_cache(&cache);
                    (result, notify)
                })
                .await;
            this.update(cx, |this, cx| {
                this.update_checking = false;
                // An automatic check only banners a version not seen
                // before; the forced button always shows the panel.
                this.update = if force || notify {
                    Some(update_panel(&check.status, CURRENT_VERSION))
                } else {
                    None
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The material actually painted: while the 3D spread is
    /// folding back, the cutaway stays on screen until it is flat.
    fn paint_mode(&self) -> MaterialMode {
        if self.mode == MaterialMode::ThreeD || self.spread.spread > 0.001 {
            MaterialMode::ThreeD
        } else {
            self.mode
        }
    }

    fn set_mode(&mut self, mode: MaterialMode, cx: &mut Context<Self>) {
        self.mode = mode;
        self.spread.open = mode == MaterialMode::ThreeD;
        self.turn_drag = None;
        cx.notify();
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            self.cancel.store(true, Ordering::Relaxed);
            self.note = Some("Cancelling scan…".to_string());
            cx.notify();
        }
    }

    /// A folder dropped on the window becomes the scan root; a
    /// dropped file scans its parent folder.
    fn drop_paths(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.drop_hover = false;
        let Some(path) = paths.0.first().cloned() else {
            cx.notify();
            return;
        };
        let root = if path.is_dir() {
            path
        } else {
            match path.parent() {
                Some(parent) => parent.to_path_buf(),
                None => return,
            }
        };
        self.set_root(root, cx);
    }

    /// Advance tile glide/fade, liquid springs and the 3D spread
    /// by the time since the last frame. Returns whether anything
    /// is still moving, so the caller can request another frame.
    /// Liquid springs advance in every mode (cheap, and settled by
    /// the time liquid is shown) but only keep frames coming in
    /// liquid mode, where they are visible.
    fn advance_animations(&mut self) -> bool {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map(|last| now.duration_since(last).as_secs_f64())
            .unwrap_or(1.0 / 60.0);
        self.last_frame = Some(now);
        let mut moving = false;
        for motion in self.tile_motion.values_mut() {
            moving |= motion.advance(dt, self.scanning);
        }
        for liquid in self.liquid_motion.values_mut() {
            let liquid_moving = liquid.advance(dt);
            if self.mode == MaterialMode::Liquid {
                moving |= liquid_moving;
            }
        }
        moving |= self.spread.advance(dt);
        moving
    }

    fn build_tiles(&mut self, area: Rect) {
        self.tiles.clear();
        self.cells.clear();
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let node = self.current(&disk);
        let scope = node.path.clone();
        let now = now_secs();
        if self.matches_only && self.filter.active() {
            // Matches-only weights direct children by matched
            // bytes; the frame layout has no such weighting, so
            // this keeps the old flat tile list in every material.
            self.build_tiles_matched(&disk, node, area);
            let detail = self.paint_mode() == MaterialMode::ThreeD;
            self.apply_motion(area, detail);
            if detail {
                self.extrude_tiles(area);
            }
            return;
        }
        let detail = self.paint_mode() == MaterialMode::ThreeD;
        let options = if detail {
            FrameOptions::detail()
        } else {
            FrameOptions::default()
        };
        let cells = layout_frames(node, area, options);
        // Filter dimming: a cell stays lit when a matched item is
        // inside it or it sits inside a matched item (detail mode
        // expands cleanup items, so their contents stay lit).
        let matched: Vec<PathBuf> = if self.filter.active() {
            self.filter
                .matched_items(&disk.items, &scope, &disk.root.path, now)
                .iter()
                .map(|item| item.path.clone())
                .collect()
        } else {
            Vec::new()
        };
        let mut matched_sorted = matched;
        matched_sorted.sort();
        let matched_set: HashSet<&Path> =
            matched_sorted.iter().map(|path| path.as_path()).collect();
        let dim: Vec<bool> = cells
            .iter()
            .map(|cell| {
                self.filter.active()
                    && !cell.is_rest
                    && !cell_has_match(&cell.path, &matched_sorted, &matched_set)
            })
            .collect();
        self.tiles = cells
            .iter()
            .zip(dim)
            .map(|(cell, dim)| {
                let (target, enter_path) = if cell.is_rest {
                    (TileTarget::Rest, None)
                } else if cell.is_dir {
                    (
                        TileTarget::Dir(cell.path.clone()),
                        Some(cell.deep_path.clone()),
                    )
                } else {
                    (
                        TileTarget::File(
                            cell.name.clone(),
                            cell.path.clone(),
                            cell.bytes,
                            // Resolved on click from the parent
                            // folder; frame cells carry no mtime.
                            0,
                        ),
                        None,
                    )
                };
                let hex = if cell.is_group {
                    0x111827
                } else if cell.is_item {
                    0xb91c1c
                } else if cell.is_dir {
                    0x334155
                } else if cell.is_rest {
                    0x1e293b
                } else {
                    file_color_hex(&cell.name)
                };
                Tile {
                    selected: !cell.is_rest
                        && self.manual.iter().any(|item| item.path == cell.path),
                    rect: cell.rect,
                    label: cell.title.clone(),
                    bytes: cell.bytes,
                    color: rgb(hex).into(),
                    hex,
                    target,
                    hover: if cell.is_rest {
                        format!("small files  ·  {}", size_text(cell.bytes))
                    } else {
                        format!("{}  ·  {}", cell.path.display(), size_text(cell.bytes))
                    },
                    depth: cell.depth,
                    is_group: cell.is_group,
                    head_height: cell.head_height,
                    kind: cell.kind,
                    level: cell.level(),
                    wave: [0.0; 3],
                    stir: 0.0,
                    alpha: if dim { 0.3 } else { 1.0 },
                    seen: 1.0,
                    enter_path,
                    faces: None,
                }
            })
            .collect();
        if detail {
            self.extrude_tiles(area);
        }
        self.cells = cells;
        self.apply_motion(area, detail);
        // Hit testing reads the cells, so keep their rects at the
        // gliding display position, not the layout rest position.
        for (cell, tile) in self.cells.iter_mut().zip(&self.tiles) {
            cell.rect = tile.rect;
        }
    }

    /// Project tiles into the 3D cutaway: one layer per frame
    /// depth, root parts at the bottom, deeper cells spread above
    /// them. Bloat slabs extrude taller than dry ones.
    fn extrude_tiles(&mut self, area: Rect) {
        let layers = self
            .tiles
            .iter()
            .map(|tile| tile.depth as usize + 1)
            .max()
            .unwrap_or(1);
        let ease = self.spread.ease();
        let turn = self.turn;
        for tile in &mut self.tiles {
            let projection = layer_projection(area, tile.depth as usize, layers, ease, turn);
            let base = projection.project_rect(area, tile.rect);
            let depth = (4.0 + 16.0 * tile.level) * ease;
            tile.faces = Some(extrude_polygon(base, depth, turn));
        }
    }

    /// The pre-frames tile list, kept for matches-only: direct
    /// children weighted by matched bytes, loose files hidden.
    fn build_tiles_matched(&mut self, disk: &Disk, node: &Node, area: Rect) {
        let scope = node.path.clone();
        let now = now_secs();
        type Entry = (String, u64, u32, TileTarget, String, f64, Option<Kind>);
        let mut entries: Vec<Entry> = Vec::new();
        for child in &node.children {
            let matched = self.filter.matched_bytes_under(
                &disk.items,
                &scope,
                &disk.root.path,
                &child.path,
                now,
            );
            if matched == 0 {
                continue;
            }
            let hex = if child.category.is_some() {
                0xb91c1c
            } else {
                0x334155
            };
            let level = if child.bytes == 0 {
                0.0
            } else {
                child.bloat_bytes() as f64 / child.bytes as f64
            };
            entries.push((
                child.name.clone(),
                matched,
                hex,
                TileTarget::Dir(child.path.clone()),
                format!("{}  ·  {}", child.path.display(), size_text(child.bytes)),
                level,
                child.category,
            ));
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        // Upstream cell inclusion: at most 160 parts, each at least
        // MIN_AREA square points; the remainder is one "small files" cell.
        let total: u64 = entries.iter().map(|e| e.1).sum();
        let area_pt = (area.w * area.h).max(1.0);
        let min_bytes = (total as f64 * MIN_TILE_AREA / area_pt) as u64 + 1;
        let mut kept: Vec<Entry> = Vec::new();
        let mut rest_bytes: u64 = 0;
        for entry in entries {
            if kept.len() < MAX_TILES && entry.1 >= min_bytes {
                kept.push(entry);
            } else {
                rest_bytes += entry.1;
            }
        }
        if rest_bytes >= min_bytes && !kept.is_empty() {
            kept.push((
                "small files".to_string(),
                rest_bytes,
                0x1e293b,
                TileTarget::Rest,
                format!("small files  ·  {}", size_text(rest_bytes)),
                0.0,
                None,
            ));
        }
        let sizes: Vec<f64> = kept.iter().map(|e| e.1 as f64).collect();
        let rects = squarify(&sizes, area);
        self.tiles = kept
            .into_iter()
            .zip(rects)
            .map(|((label, bytes, hex, target, hover, level, kind), rect)| {
                let selected = match &target {
                    TileTarget::Dir(path) => self.manual.iter().any(|item| &item.path == path),
                    TileTarget::File(_, path, _, _) => {
                        self.manual.iter().any(|item| &item.path == path)
                    }
                    TileTarget::Rest => false,
                };
                let enter_path = match &target {
                    TileTarget::Dir(path) => Some(path.clone()),
                    _ => None,
                };
                Tile {
                    selected,
                    rect,
                    label,
                    bytes,
                    color: rgb(hex).into(),
                    hex,
                    target,
                    hover,
                    depth: 0,
                    is_group: false,
                    head_height: 0.0,
                    kind,
                    level,
                    wave: [0.0; 3],
                    stir: 0.0,
                    alpha: 1.0,
                    seen: 1.0,
                    enter_path,
                    faces: None,
                }
            })
            .collect();
    }

    /// Fold glide/fade and liquid-spring state into the freshly
    /// laid-out tiles. Motion is keyed by path and positions are
    /// fractions of the map area, so a tile glides from its
    /// previous rect when a scan snapshot re-lays the map out,
    /// and a new tile fades in. In the 3D cutaway the spread is
    /// the motion, so rects stay at rest and only fade/level
    /// apply. State for tiles no longer shown is dropped.
    fn apply_motion(&mut self, area: Rect, detail: bool) {
        let mut live: HashSet<PathBuf> = HashSet::new();
        for tile in &mut self.tiles {
            let Some(path) = tile.path().map(|path| path.to_path_buf()) else {
                continue;
            };
            live.insert(path.clone());
            let rest = Rect::new(
                tile.rect.x / area.w.max(1.0),
                tile.rect.y / area.h.max(1.0),
                tile.rect.w / area.w.max(1.0),
                tile.rect.h / area.h.max(1.0),
            );
            let motion = self
                .tile_motion
                .entry(path.clone())
                .or_insert_with(|| TileMotion::appearing(rest));
            motion.rest = rest;
            tile.seen = motion.seen;
            tile.alpha *= motion.seen as f32;
            if !detail {
                tile.rect = Rect::new(
                    motion.now.x * area.w,
                    motion.now.y * area.h,
                    (motion.now.w * area.w).max(0.0),
                    (motion.now.h * area.h).max(0.0),
                );
            }
            if tile.level > 0.0 || tile.kind.is_some() {
                let liquid = self.liquid_motion.entry(path).or_insert_with(|| {
                    LiquidMotion::new(tile.rect.w, tile.rect.h, tile.level)
                });
                liquid.goal = tile.level;
                liquid.width = tile.rect.w.max(1.0);
                liquid.height = tile.rect.h.max(1.0);
                tile.level = liquid.level.clamp(0.0, 1.0);
                tile.wave = liquid.wave;
                tile.stir = liquid.stir;
            }
        }
        self.tile_motion.retain(|path, _| live.contains(path));
        self.liquid_motion.retain(|path, _| live.contains(path));
    }

    fn map_offset_y(&self) -> f64 {
        (HEADER_H + TOOLBAR_H + if self.show_volumes { VOLUMES_H } else { 0.0 }) as f64
    }

    fn tile_at(&self, event_position: Point<Pixels>) -> Option<Tile> {
        let x = f32::from(event_position.x) as f64;
        let y = f32::from(event_position.y) as f64 - self.map_offset_y();
        if self.paint_mode() == MaterialMode::ThreeD {
            let boxes: Vec<BoxFaces> =
                self.tiles.iter().filter_map(|tile| tile.faces).collect();
            if boxes.len() == self.tiles.len() && !boxes.is_empty() {
                return hit_test_boxes(&boxes, x, y)
                    .map(|(index, _face)| self.tiles[index].clone());
            }
        }
        if !self.cells.is_empty() && self.cells.len() == self.tiles.len() {
            // Frames precede their children, so the last cell
            // containing the point is the front-most: a title band
            // or gap hits the frame, the interior hits the child.
            return hit_test(&self.cells, x, y).map(|index| self.tiles[index].clone());
        }
        self.tiles
            .iter()
            .rev()
            .find(|tile| tile.rect.contains(x, y))
            .cloned()
    }

    fn on_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.search_focused = false;
        self.menu = None;
        let tile = self.tile_at(event.position);
        if event.modifiers.control || event.modifiers.platform {
            if let Some(tile) = tile {
                self.toggle_manual(&tile);
            }
            cx.notify();
            return;
        }
        if self.paint_mode() == MaterialMode::ThreeD {
            // Hold the click until mouse-up: a drag past 4pt turns
            // the cutaway, anything less still selects.
            self.turn_drag = Some(TurnDrag {
                start_x: f32::from(event.position.x),
                start_turn: self.turn,
                moved: false,
                pending: tile.map(|tile| (tile, event.click_count)),
            });
            return;
        }
        if let Some(tile) = tile {
            self.activate_tile(tile, event.click_count, cx);
        }
    }

    fn on_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(drag) = self.turn_drag.take()
            && !drag.moved
            && let Some((tile, click_count)) = drag.pending
        {
            self.activate_tile(tile, click_count, cx);
        }
    }

    /// Click a tile: inspect a folder/file, enter a folder on
    /// double-click (the deep end of a collapsed chain).
    fn activate_tile(&mut self, tile: Tile, click_count: usize, cx: &mut Context<Self>) {
        if let Some(path) = tile.path().map(|path| path.to_path_buf())
            && let Some(liquid) = self.liquid_motion.get_mut(&path)
        {
            liquid.splash(tile.rect.w * 0.5, 46.0);
        }
        let now = now_secs();
        match tile.target {
            TileTarget::Dir(path) => {
                if click_count >= 2 {
                    let enter = tile.enter_path.clone().unwrap_or_else(|| path.clone());
                    self.enter_path(&enter);
                } else if let Some(disk) = &self.disk {
                    self.inspect = find_node(&disk.root, &path)
                        .map(|node| inspect_node(node, &disk.root.path, now));
                }
                cx.notify();
            }
            TileTarget::File(name, path, bytes, modified) => {
                let modified = if modified == 0 {
                    self.disk
                        .as_ref()
                        .map(|disk| file_modified(disk, &path))
                        .unwrap_or(0)
                } else {
                    modified
                };
                self.inspect = Some(inspect_file(&name, &path, bytes, modified, now));
                cx.notify();
            }
            TileTarget::Rest => {}
        }
    }

    fn on_hover(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some(drag) = &mut self.turn_drag {
            let dx = f32::from(event.position.x) - drag.start_x;
            if dx.abs() > 4.0 {
                drag.moved = true;
            }
            if drag.moved {
                self.turn = clamp_turn(drag.start_turn + dx as f64 / 600.0);
                cx.notify();
                return;
            }
        }
        let hover = self.tile_at(event.position).map(|tile| tile.hover);
        if hover != self.hover {
            self.hover = hover;
            cx.notify();
        }
    }

    fn on_right_click(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if let Some(tile) = self.tile_at(event.position) {
            let (path, is_dir) = match &tile.target {
                TileTarget::Dir(path) => (path.clone(), true),
                TileTarget::File(_, path, _, _) => (path.clone(), false),
                TileTarget::Rest => return,
            };
            self.menu = Some((
                f32::from(event.position.x),
                f32::from(event.position.y),
                path,
                is_dir,
            ));
            cx.notify();
        }
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let start = self.root_path.clone();
        cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move { crate::platform::pick_folder(&start) })
                .await;
            if let Some(path) = picked {
                this.update(cx, |this, cx| this.set_root(path, cx)).ok();
            }
        })
        .detach();
    }

    fn on_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.platform {
            match event.keystroke.key.as_str() {
                "r" => {
                    self.start_scan(cx);
                    cx.stop_propagation();
                }
                "o" => {
                    self.pick_folder(cx);
                    cx.stop_propagation();
                }
                "f" => {
                    self.search_focused = true;
                    cx.notify();
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        if self.search_focused {
            match event.keystroke.key.as_str() {
                "backspace" => {
                    self.filter.query.pop();
                    self.filter_changed();
                    cx.notify();
                }
                "escape" | "enter" => {
                    self.search_focused = false;
                    cx.notify();
                }
                _ => {
                    if let Some(text) = &event.keystroke.key_char
                        && !text.is_empty()
                    {
                        self.filter.query.push_str(text);
                        self.filter_changed();
                        cx.notify();
                    }
                }
            }
            cx.stop_propagation();
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                if self.menu.take().is_some() {
                    cx.notify();
                    cx.stop_propagation();
                } else if self.inspect.take().is_some() || self.stack.pop().is_some() {
                    self.hover = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            "delete" => {
                self.delete_manual(cx);
                cx.stop_propagation();
            }
            "backspace" => {
                if self.stack.pop().is_some() {
                    self.inspect = None;
                    self.hover = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            _ => {}
        }
    }
}

fn find_node<'a>(node: &'a Node, path: &Path) -> Option<&'a Node> {
    if node.path == path {
        return Some(node);
    }
    node.children
        .iter()
        .find_map(|child| find_node(child, path))
}

/// Whether a matched item sits inside `path` or `path` sits
/// inside a matched item. `sorted` is the matched paths sorted,
/// `set` the same paths for ancestor checks.
fn cell_has_match(path: &Path, sorted: &[PathBuf], set: &HashSet<&Path>) -> bool {
    if path.ancestors().any(|ancestor| set.contains(ancestor)) {
        return true;
    }
    let index = sorted.partition_point(|matched| matched.as_path() < path);
    sorted
        .get(index)
        .is_some_and(|matched| matched.starts_with(path))
}

/// Modification time of a loose file, looked up in its parent
/// folder (frame cells carry no mtime). 0 when not found.
fn file_modified(disk: &Disk, path: &Path) -> u64 {
    path.parent()
        .and_then(|parent| find_node(&disk.root, parent))
        .and_then(|node| node.loose.iter().find(|file| file.path == path))
        .map(|file| file.modified)
        .unwrap_or(0)
}

/// File-extension glass colors from the upstream README.
fn file_color_hex(name: &str) -> u32 {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" => 0x7e3a5e, // plum
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "svg" | "bmp" => 0xa84a5e, // rose
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => 0x6d4a8a, // violet
        "zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar" | "dmg" | "iso" => 0xa87a2e, // amber
        // taupe
        "pdf" | "doc" | "docx" | "txt" | "md" | "xls" | "xlsx" | "ppt" | "pptx" => 0x8a7a63,
        _ => 0x475569,
    }
}

impl Render for LeechView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bounds = window.bounds();
        let width = f32::from(bounds.size.width);
        let height = f32::from(bounds.size.height);
        let now = now_secs();
        let sidebar = self.view == View::Map && self.inspect.is_some();
        let map_area = Rect::new(
            0.0,
            0.0,
            (width - if sidebar { SIDEBAR_W } else { 0.0 }).max(0.0) as f64,
            (height
                - HEADER_H
                - TOOLBAR_H
                - if self.show_volumes { VOLUMES_H } else { 0.0 }
                - FOOTER_H)
                .max(0.0) as f64,
        );
        let animating = self.advance_animations();
        if self.view == View::Map {
            self.build_tiles(map_area);
        }
        // Frames only while scanning or something is moving:
        // glide/fade, liquid springs, the 3D spread.
        let fading = self.tiles.iter().any(|tile| tile.seen < 0.999);
        if self.view == View::Map && (animating || fading || self.scanning) {
            window.request_animation_frame();
        }
        let paint_mode = self.paint_mode();
        let tiles = self.tiles.clone();
        let disk = self.disk.clone();

        // Header summary + breadcrumb segments.
        let (summary, crumbs): (String, Vec<(String, usize)>) = match &disk {
            Some(disk) => {
                let node = self.current(disk);
                let mut crumbs = vec![(disk.root.path.to_string_lossy().into_owned(), 0usize)];
                for (depth, path) in self.stack.iter().enumerate() {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    crumbs.push((name, depth + 1));
                }
                (
                    format!(
                        "{}{}  ·  {} bloat in {} items  ·  {} files  ·  changed {}{}",
                        if self.scanning {
                            "Scanning…  "
                        } else if disk.cancelled {
                            "Cancelled  "
                        } else {
                            ""
                        },
                        size_text(node.bytes),
                        size_text(node.bloat_bytes()),
                        count_text(
                            disk.items
                                .iter()
                                .filter(|item| item.kind != Kind::Tree)
                                .count() as u64
                        ),
                        count_text(disk.files),
                        age_text(now.saturating_sub(node.modified) / 86_400),
                        if disk.denied > 0 {
                            format!("  ·  {} private", count_text(disk.denied))
                        } else {
                            String::new()
                        },
                    ) + &if self.space.total > 0 {
                        format!(
                            "  ·  {} ({:.0}% used)",
                            self.space.gauge_text(),
                            self.space.used_fraction().unwrap_or(0.0) * 100.0
                        )
                    } else {
                        String::new()
                    },
                    crumbs,
                )
            }
            None => (
                if self.scanning {
                    "Scanning…".to_string()
                } else {
                    String::new()
                },
                vec![(self.root_path.to_string_lossy().into_owned(), 0)],
            ),
        };
        let crumb_elements: Vec<AnyElement> = crumbs
            .into_iter()
            .flat_map(|(label, depth)| {
                let separator: AnyElement = div()
                    .text_color(rgb(0x64748b))
                    .child(if depth == 0 { "" } else { " / " })
                    .into_any_element();
                let crumb: AnyElement = div()
                    .id(("crumb", depth))
                    .cursor_pointer()
                    .hover(|style| style.text_color(rgb(0xf8fafc)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.stack.truncate(depth);
                        this.inspect = None;
                        this.hover = None;
                        this.page = 0;
                        cx.notify();
                    }))
                    .child(label)
                    .into_any_element();
                [separator, crumb]
            })
            .collect();

        // Toolbar: search, thresholds, matches-only, reset, chips.
        let scope = disk
            .as_ref()
            .map(|disk| self.current(disk).path.clone())
            .unwrap_or_else(|| self.root_path.clone());
        let (matched_count, matched_bytes, sums) = match &disk {
            Some(disk) => {
                let matched = self
                    .filter
                    .matched_items(&disk.items, &scope, &disk.root.path, now);
                (
                    matched.len(),
                    matched.iter().map(|item| item.bytes).sum::<u64>(),
                    self.filter
                        .category_sums(&disk.items, &scope, &disk.root.path, now),
                )
            }
            None => (0, 0, [(0, 0); 15]),
        };
        let search_label = if self.filter.query.is_empty() {
            if self.search_focused {
                "|".to_string()
            } else if self.filter.trees {
                "Search worktree paths…".to_string()
            } else {
                "Search path or category…".to_string()
            }
        } else if self.search_focused {
            format!("{}|", self.filter.query)
        } else {
            self.filter.query.clone()
        };
        let chips: Vec<AnyElement> = KINDS
            .iter()
            .filter(|kind| sums[kind.index()].1 > 0 || self.filter.kind_selected(**kind))
            .map(|kind| {
                let kind = *kind;
                let (bytes, count) = sums[kind.index()];
                let selected = self.filter.kind_selected(kind);
                button(
                    ("chip", kind.index()),
                    format!(
                        "{}{} {} · {}",
                        if selected { "✓ " } else { "" },
                        kind.label(),
                        count_text(count),
                        size_text(bytes)
                    ),
                    selected,
                )
                .text_sm()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.filter.toggle_kind(kind);
                    this.filter_changed();
                    cx.notify();
                }))
                .into_any_element()
            })
            .collect();

        let toolbar = div()
            .h(px(TOOLBAR_H))
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_2()
            .bg(rgb(0x16213a))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("search")
                            .w(px(320.0))
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x0f172a))
                            .border_1()
                            .border_color(if self.search_focused {
                                rgb(0x38bdf8)
                            } else {
                                rgb(0x334155)
                            })
                            .cursor_pointer()
                            .text_color(if self.filter.query.is_empty() && !self.search_focused {
                                rgb(0x64748b)
                            } else {
                                rgb(0xe2e8f0)
                            })
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.search_focused = true;
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }))
                            .child(search_label),
                    )
                    .child(
                        button("mode-cleanup", "Cleanup".to_string(), !self.filter.trees).on_click(
                            cx.listener(|this, _event, _window, cx| {
                                if this.filter.trees {
                                    this.filter.trees = false;
                                    this.filter_changed();
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .child(
                        button("mode-trees", "Worktrees".to_string(), self.filter.trees).on_click(
                            cx.listener(|this, _event, _window, cx| {
                                if !this.filter.trees {
                                    this.filter.trees = true;
                                    this.filter_changed();
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .child(
                        button(
                            "size-filter",
                            format!("Size ≥ {}", SIZE_LABELS[self.filter.size_idx]),
                            self.filter.size_idx > 0,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.filter.size_idx =
                                    (this.filter.size_idx + 1) % SIZE_LABELS.len();
                                this.filter_changed();
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button(
                            "age-filter",
                            format!("Unchanged ≥ {}", AGE_LABELS[self.filter.age_idx]),
                            self.filter.age_idx > 0,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.filter.age_idx = (this.filter.age_idx + 1) % AGE_LABELS.len();
                                this.filter_changed();
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button(
                            "matches-only",
                            "Matches only".to_string(),
                            self.matches_only,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.matches_only = !this.matches_only;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button("reset-filters", "Reset".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.filter.reset();
                                this.matches_only = false;
                                this.page = 0;
                                this.selection.clear();
                                cx.notify();
                            },
                        )),
                    )
                    .child(div().flex_1())
                    .child(div().text_sm().text_color(rgb(0x94a3b8)).child(format!(
                        "{} matched · {}",
                        count_text(matched_count as u64),
                        size_text(matched_bytes)
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .children(if chips.is_empty() {
                        vec![
                            div()
                                .text_sm()
                                .text_color(rgb(0x64748b))
                                .child("No cleanup categories in this folder")
                                .into_any_element(),
                        ]
                    } else {
                        chips
                    }),
            );

        // Volumes row.
        let volumes_row = self.show_volumes.then(|| {
            let buttons: Vec<AnyElement> = self
                .volumes
                .iter()
                .enumerate()
                .map(|(index, volume)| {
                    let volume = volume.clone();
                    let space = space_of(&volume.path);
                    let label = if space.total > 0 {
                        format!("{} · {}", volume.path.to_string_lossy(), space.gauge_text())
                    } else {
                        volume.path.to_string_lossy().into_owned()
                    };
                    let active = volume.path == self.root_path;
                    button(("volume", index), label, active)
                        .text_sm()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| match validate_mount(&volume) {
                                Ok(path) => this.set_root(path, cx),
                                Err(problem) => {
                                    this.note = Some(problem);
                                    this.show_volumes = false;
                                    cx.notify();
                                }
                            },
                        ))
                        .into_any_element()
                })
                .collect();
            div()
                .h(px(VOLUMES_H))
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_4()
                .bg(rgb(0x16213a))
                .children(buttons)
        });

        // Main area per view.
        let main: AnyElement = match self.view {
            View::Map => {
                let sidebar_element = self.inspect.clone().map(|inspect| {
                    let path = inspect.path.clone();
                    let open_path = path.clone();
                    let reveal_path = path.clone();
                    let copy_path = path.clone();
                    let enter_path = path.clone();
                    let can_enter = inspect.is_dir && path != scope;
                    div()
                        .w(px(SIDEBAR_W))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .px_4()
                        .py_3()
                        .bg(rgb(0x1e293b))
                        .child(div().text_lg().child(inspect.title.clone()))
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(0xf87171))
                                .child(inspect.kind_label.clone()),
                        )
                        .children((!inspect.status.is_empty()).then(|| {
                            div()
                                .text_sm()
                                .text_color(rgb(0xfbbf24))
                                .child(inspect.status.clone())
                        }))
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(0x94a3b8))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis_start()
                                .child(inspect.path.to_string_lossy().into_owned()),
                        )
                        .child(div().child(format!(
                            "{}  ·  changed {}",
                            size_text(inspect.bytes),
                            age_text(inspect.age_days)
                        )))
                        .children((!inspect.remedy.is_empty()).then(|| {
                            div()
                                .text_sm()
                                .text_color(rgb(0x94a3b8))
                                .child(inspect.remedy.clone())
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap_2()
                                .children(can_enter.then(|| {
                                    button("inspect-enter", "Enter".to_string(), false).on_click(
                                        cx.listener(move |this, _event, _window, cx| {
                                            this.enter_path(&enter_path);
                                            cx.notify();
                                        }),
                                    )
                                }))
                                .child(button("inspect-open", "Open".to_string(), false).on_click(
                                    cx.listener(move |_this, _event, _window, _cx| {
                                        let path = open_path.clone();
                                        std::thread::spawn(move || {
                                            crate::platform::open_path(&path);
                                        });
                                    }),
                                ))
                                .child(
                                    button("inspect-reveal", "Reveal".to_string(), false).on_click(
                                        cx.listener(move |_this, _event, _window, _cx| {
                                            let path = reveal_path.clone();
                                            std::thread::spawn(move || {
                                                crate::platform::reveal_path(&path);
                                            });
                                        }),
                                    ),
                                )
                                .child(
                                    button("inspect-copy", "Copy Path".to_string(), false)
                                        .on_click(cx.listener(
                                            move |_this, _event, _window, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_path.to_string_lossy().into_owned(),
                                                ));
                                            },
                                        )),
                                ),
                        )
                        .children((inspect.status.starts_with("Linked worktree")).then(|| {
                            let check_path = path.clone();
                            let checking = self.checking;
                            let review_lines: Vec<AnyElement> = match &self.review {
                                Some((reviewed, review)) if *reviewed == path => [
                                    review.branch.clone(),
                                    review.local.clone(),
                                    review.remote.clone(),
                                    review.pr.clone(),
                                    review.verdict.clone(),
                                ]
                                .into_iter()
                                .map(|line| {
                                    div()
                                        .text_sm()
                                        .text_color(rgb(0x94a3b8))
                                        .child(line)
                                        .into_any_element()
                                })
                                .collect(),
                                _ => Vec::new(),
                            };
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    button(
                                        "inspect-check",
                                        if checking {
                                            "Checking…".to_string()
                                        } else {
                                            "Check local + GitHub".to_string()
                                        },
                                        checking,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            this.check_worktree(check_path.clone(), cx);
                                        },
                                    )),
                                )
                                .children(review_lines)
                                .into_any_element()
                        }))
                        .into_any_element()
                });
                let drop_hover = self.drop_hover;
                let drop_weak = cx.entity().downgrade();
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .flex_1()
                            .relative()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                    this.on_click(event, window, cx);
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                |this, event: &MouseMoveEvent, _window, cx| {
                                    this.on_hover(event, cx);
                                },
                            ))
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                                    this.on_mouse_up(event, cx);
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                    this.on_right_click(event, cx);
                                }),
                            )
                            .on_drop(cx.listener(
                                |this, paths: &ExternalPaths, _window, cx| {
                                    this.drop_paths(paths, cx);
                                },
                            ))
                            .drag_over::<ExternalPaths>(
                                move |style, _paths, _window, cx| {
                                    let weak = drop_weak.clone();
                                    weak.update(cx, |this, cx| {
                                        if !this.drop_hover {
                                            this.drop_hover = true;
                                            cx.notify();
                                        }
                                    })
                                    .ok();
                                    style.bg(rgb(0x1e3a5f))
                                },
                            )
                            .on_file_drop_exit(cx.listener(
                                |this, _event, _window, cx| {
                                    this.drop_hover = false;
                                    cx.notify();
                                },
                            ))
                            .child(
                                canvas(
                                    |_bounds, _window, _cx| {},
                                    move |bounds, _state, window, cx| {
                                        paint_tiles(&tiles, paint_mode, bounds, window, cx);
                                    },
                                )
                                .size_full(),
                            )
                            .children(drop_hover.then(|| {
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .size_full()
                                    .border_2()
                                    .border_color(rgb(0x38bdf8))
                                    .into_any_element()
                            })),
                    )
                    .children(sidebar_element)
                    .into_any_element()
            }
            View::Cleanup | View::Review => {
                let reviewing = self.view == View::Review;
                let mut results: Vec<&crate::engine::scan::Item> = match &disk {
                    Some(disk) if reviewing => self.selection.selected_items(&disk.items),
                    Some(disk) => self
                        .filter
                        .matched_items(&disk.items, &scope, &disk.root.path, now),
                    None => Vec::new(),
                };
                if !reviewing {
                    sort_items(&mut results, self.sort);
                }
                let pages = page_count(results.len(), PAGE_SIZE).max(1);
                let page = self.page.min(pages - 1);
                let page_items = if reviewing {
                    &results[..]
                } else {
                    page_slice(&results, page, PAGE_SIZE)
                };
                let selected_bytes = disk
                    .as_ref()
                    .map(|disk| self.selection.total_bytes(&disk.items))
                    .unwrap_or(0);
                let rows: Vec<AnyElement> = page_items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let path = item.path.clone();
                        let checked = self.selection.contains(&item.path);
                        let root_path = disk
                            .as_ref()
                            .map(|disk| disk.root.path.clone())
                            .unwrap_or_default();
                        let eligible = can_trash(item, &root_path);
                        let block_reason = trash_block_reason(item, &root_path);
                        let title = disk
                            .as_ref()
                            .map(|disk| item_title(item, &disk.root.path))
                            .unwrap_or_else(|| item.name.clone());
                        div()
                            .id(("cleanup-row", index))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px_4()
                            .py_2()
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x1e293b)))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                if this.view == View::Cleanup && eligible {
                                    this.selection.toggle(&path);
                                    this.armed = false;
                                    cx.notify();
                                }
                            }))
                            .child(div().child(if !eligible {
                                "—"
                            } else if checked {
                                "☑"
                            } else {
                                "☐"
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(div().truncate().child(title))
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgb(0x64748b))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis_start()
                                            .child(item.path.to_string_lossy().into_owned()),
                                    ),
                            )
                            .child(div().text_sm().text_color(rgb(0xf87171)).child(
                                match block_reason {
                                    Some(reason) => reason.to_string(),
                                    None => item.kind.label().to_string(),
                                },
                            ))
                            .child(div().child(size_text(item.bytes)))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x94a3b8))
                                    .child(age_text(now.saturating_sub(item.newest) / 86_400)),
                            )
                            .into_any_element()
                    })
                    .collect();
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_4()
                            .py_2()
                            .child(div().text_lg().child(if reviewing {
                                "Review cleanup"
                            } else if self.filter.trees {
                                "Git worktrees"
                            } else {
                                "Cleanup"
                            }))
                            .child(div().text_sm().text_color(rgb(0x94a3b8)).child(format!(
                                "{} selected · {}",
                                count_text(self.selection.len() as u64),
                                size_text(selected_bytes)
                            )))
                            .child(div().flex_1())
                            .children((!reviewing).then(|| {
                                button("cleanup-sort", format!("{} ↓", self.sort.label()), false)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.sort = this.sort.toggle();
                                        this.page = 0;
                                        cx.notify();
                                    }))
                            }))
                            .children((!reviewing && page > 0).then(|| {
                                button("cleanup-prev", "‹ Prev".to_string(), false).on_click(
                                    cx.listener(|this, _event, _window, cx| {
                                        this.page = this.page.saturating_sub(1);
                                        cx.notify();
                                    }),
                                )
                            }))
                            .children((!reviewing).then(|| {
                                div().text_sm().text_color(rgb(0x94a3b8)).child(format!(
                                    "Page {} of {}",
                                    page + 1,
                                    pages
                                ))
                            }))
                            .children((!reviewing && page + 1 < pages).then(|| {
                                button("cleanup-next", "Next ›".to_string(), false).on_click(
                                    cx.listener(|this, _event, _window, cx| {
                                        this.page += 1;
                                        cx.notify();
                                    }),
                                )
                            }))
                            .children((!self.selection.is_empty()).then(|| {
                                button("cleanup-clear", "Clear".to_string(), false).on_click(
                                    cx.listener(|this, _event, _window, cx| {
                                        this.selection.clear();
                                        this.view = View::Cleanup;
                                        cx.notify();
                                    }),
                                )
                            }))
                            .children(reviewing.then(|| {
                                button("cleanup-back", "Back".to_string(), false).on_click(
                                    cx.listener(|this, _event, _window, cx| {
                                        this.view = View::Cleanup;
                                        this.armed = false;
                                        cx.notify();
                                    }),
                                )
                            }))
                            .children(reviewing.then(|| {
                                let label = if self.busy {
                                    "Moving…".to_string()
                                } else if self.armed {
                                    format!(
                                        "Confirm move {} · {}",
                                        count_text(self.selection.len() as u64),
                                        size_text(selected_bytes)
                                    )
                                } else {
                                    "Move to Trash".to_string()
                                };
                                button("cleanup-trash", label, self.armed).on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        if this.armed {
                                            this.move_to_trash(cx);
                                        } else if !this.selection.is_empty() && !this.busy {
                                            this.armed = true;
                                            cx.notify();
                                        }
                                    },
                                ))
                            }))
                            .children((!reviewing).then(|| {
                                button(
                                    "cleanup-review",
                                    "Review".to_string(),
                                    !self.selection.is_empty(),
                                )
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        if !this.selection.is_empty() {
                                            this.view = View::Review;
                                            this.armed = false;
                                            cx.notify();
                                        }
                                    },
                                ))
                            })),
                    )
                    .children(reviewing.then(|| {
                        div()
                            .px_4()
                            .py_1()
                            .text_sm()
                            .text_color(rgb(0x94a3b8))
                            .child(if self.armed {
                                "Press Confirm to move these folders to the Trash. \
                                 Nothing is emptied; you can restore them from Trash."
                            } else {
                                "Check all paths. Folders include all contents. \
                                 Every path is revalidated before anything moves."
                            })
                    }))
                    .child(
                        div()
                            .id("cleanup-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .children(if rows.is_empty() {
                                vec![
                                    div()
                                        .px_4()
                                        .py_3()
                                        .text_color(rgb(0x64748b))
                                        .child(if reviewing {
                                            "Nothing selected"
                                        } else if self.filter.trees {
                                            "No linked worktrees match in this folder"
                                        } else {
                                            "No cleanup candidates match in this folder"
                                        })
                                        .into_any_element(),
                                ]
                            } else {
                                rows
                            }),
                    )
                    .into_any_element()
            }
        };

        let footer = self
            .note
            .clone()
            .or_else(|| self.hover.clone())
            .or_else(|| {
                (paint_mode == MaterialMode::ThreeD)
                    .then(|| "Drag to turn · Click to select".to_string())
            })
            .unwrap_or_else(|| match &disk {
                Some(disk) => match disk
                    .items
                    .iter()
                    .find(|item| item.kind != Kind::Tree)
                    .or_else(|| disk.items.first())
                {
                    Some(item) => {
                        let inspect = inspect_item(item, &disk.root.path, now);
                        format!(
                            "Largest: {} ({}) · {} · {} · changed {} · {}",
                            inspect.title,
                            item.path.display(),
                            item.kind.label(),
                            size_text(item.bytes),
                            age_text(inspect.age_days),
                            item.kind.remedy()
                        )
                    }
                    None => "Click to inspect · double-click to enter · Ctrl+O opens a folder"
                        .to_string(),
                },
                None => "Scanning…".to_string(),
            });
        let can_go_up = !self.stack.is_empty();
        let in_cleanup = self.view != View::Map;

        // Estimate meter: kept vs cleanup share of the shown
        // folder, captioned with the volume's free-of-total. On
        // Windows sizes are logical, so the tube shows capacity
        // only and the header carries the not-space-freed line.
        let (kept_bytes, cleanup_bytes) = match &disk {
            Some(disk) => {
                let node = self.current(disk);
                (
                    node.bytes.saturating_sub(node.bloat_bytes()),
                    node.bloat_bytes(),
                )
            }
            None => (0, 0),
        };
        #[cfg(windows)]
        let (segment_a, segment_b) = (
            150.0 * self.space.used_fraction().unwrap_or(0.0) as f32,
            0.0,
        );
        #[cfg(not(windows))]
        let (segment_a, segment_b) = {
            let total = kept_bytes + cleanup_bytes;
            if total == 0 {
                (0.0, 0.0)
            } else {
                let kept = 150.0 * kept_bytes as f32 / total as f32;
                (kept, 150.0 - kept)
            }
        };
        let meter_caption = if self.space.total > 0 {
            self.space.gauge_text()
        } else {
            format!(
                "{} kept · {} cleanup",
                size_text(kept_bytes),
                size_text(cleanup_bytes)
            )
        };
        let meter = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .w(px(150.0))
                    .h(px(10.0))
                    .rounded_full()
                    .bg(rgb(0x0f172a))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .child(div().w(px(segment_a)).h(px(10.0)).bg(rgb(0x475569)))
                    .child(div().w(px(segment_b)).h(px(10.0)).bg(rgb(0xb91c1c))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x94a3b8))
                    .child(meter_caption),
            );
        let mode_buttons = div().flex().flex_row().gap_1().children(
            [
                ("mode-flat", "Flat", MaterialMode::Flat),
                ("mode-liquid", "Liquid", MaterialMode::Liquid),
                ("mode-3d", "3D", MaterialMode::ThreeD),
            ]
            .into_iter()
            .map(|(id, label, mode)| {
                button(id, label.to_string(), self.mode == mode)
                    .text_sm()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.set_mode(mode, cx);
                    }))
                    .into_any_element()
            }),
        );

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x0f172a))
            .text_color(rgb(0xe2e8f0))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key))
            .child(
                div()
                    .h(px(HEADER_H))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .bg(rgb(0x1e293b))
                    .child(div().text_xl().child("🩸 Leech"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .children(crumb_elements),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x94a3b8))
                                    .truncate()
                                    .child(summary),
                            )
                            .children(cfg!(windows).then(|| {
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x64748b))
                                    .child("Logical size · not space freed")
                            })),
                    )
                    .child(meter)
                    .child(mode_buttons)
                    .child(
                        button(
                            "home",
                            if cfg!(target_os = "macos") {
                                "This Mac".to_string()
                            } else {
                                "Home".to_string()
                            },
                            false,
                        )
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            if cfg!(target_os = "macos") {
                                this.set_root(PathBuf::from("/"), cx);
                            } else if let Some(home) = crate::platform::home_dir() {
                                this.set_root(home, cx);
                            }
                        })),
                    )
                    .child(
                        button("open-folder", "Open…".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.pick_folder(cx);
                            },
                        )),
                    )
                    .child(
                        button(
                            "volumes",
                            if cfg!(windows) {
                                "This PC".to_string()
                            } else {
                                "Volumes".to_string()
                            },
                            self.show_volumes,
                        )
                        .on_click(
                            cx.listener(|this, _event, _window, cx| {
                                this.show_volumes = !this.show_volumes;
                                if this.show_volumes {
                                    this.volumes = list_volumes();
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        button(
                            "cleanup-toggle",
                            if in_cleanup {
                                "Map".to_string()
                            } else {
                                "Cleanup".to_string()
                            },
                            in_cleanup,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.view = if this.view == View::Map {
                                    View::Cleanup
                                } else {
                                    View::Map
                                };
                                cx.notify();
                            },
                        )),
                    )
                    .children(can_go_up.then(|| {
                        button("up", "Up".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.stack.pop();
                                this.inspect = None;
                                this.hover = None;
                                cx.notify();
                            },
                        ))
                    }))
                    .child(
                        button(
                            "updates",
                            if self.update_checking {
                                "Checking…".to_string()
                            } else {
                                "Updates".to_string()
                            },
                            self.update.is_some(),
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.check_updates(true, cx);
                            },
                        )),
                    )
                    .child(
                        button(
                            "rescan",
                            if self.scanning {
                                "Scanning…".to_string()
                            } else {
                                "Rescan".to_string()
                            },
                            false,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.start_scan(cx);
                            },
                        )),
                    )
                    .children(self.scanning.then(|| {
                        button("cancel-scan", "Cancel".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.cancel_scan(cx);
                            },
                        ))
                    })),
            )
            .child(toolbar)
            .children(volumes_row)
            .children(self.update.clone().map(|panel| {
                let update_checking = self.update_checking;
                let url = panel.url.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .bg(rgb(0x422006))
                    .child(div().child(panel.heading.clone()))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(rgb(0xfde68a))
                            .child(panel.detail.clone()),
                    )
                    .children((!url.is_empty()).then(|| {
                        button("update-open", "View release".to_string(), false).on_click(
                            cx.listener(move |_this, _event, _window, _cx| {
                                let url = url.clone();
                                std::thread::spawn(move || {
                                    crate::platform::open_path(std::path::Path::new(&url));
                                });
                            }),
                        )
                    }))
                    .child(
                        button(
                            "update-dismiss",
                            if update_checking {
                                "Cancel".to_string()
                            } else {
                                "Dismiss".to_string()
                            },
                            false,
                        )
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.update = if update_checking {
                                    Some(update_panel(&UpdateStatus::Cancelled, CURRENT_VERSION))
                                } else {
                                    None
                                };
                                cx.notify();
                            },
                        )),
                    )
                    .into_any_element()
            }))
            .child(main)
            .children(self.menu.clone().map(|(x, y, path, is_dir)| {
                let enter = path.clone();
                let open = path.clone();
                let reveal = path.clone();
                let copy = path.clone();
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(200.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .border_1()
                    .border_color(rgb(0x475569))
                    .children(is_dir.then(|| {
                        button("menu-enter", "Enter".to_string(), false).on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.menu = None;
                                this.enter_path(&enter);
                                cx.notify();
                            },
                        ))
                    }))
                    .child(
                        button("menu-open", "Open".to_string(), false).on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.menu = None;
                                let path = open.clone();
                                std::thread::spawn(move || {
                                    crate::platform::open_path(&path);
                                });
                                cx.notify();
                            },
                        )),
                    )
                    .child(button("menu-reveal", "Reveal".to_string(), false).on_click(
                        cx.listener(move |this, _event, _window, cx| {
                            this.menu = None;
                            let path = reveal.clone();
                            std::thread::spawn(move || {
                                crate::platform::reveal_path(&path);
                            });
                            cx.notify();
                        }),
                    ))
                    .child(
                        button("menu-copy", "Copy Path".to_string(), false).on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.menu = None;
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy.to_string_lossy().into_owned(),
                                ));
                                cx.notify();
                            },
                        )),
                    )
                    .into_any_element()
            }))
            .child(
                div()
                    .h(px(FOOTER_H))
                    .flex()
                    .items_center()
                    .px_4()
                    .bg(rgb(0x1e293b))
                    .text_sm()
                    .text_color(rgb(0x94a3b8))
                    .child(div().truncate().child(footer)),
            )
    }
}

fn with_alpha(mut color: Hsla, alpha: f32) -> Hsla {
    color.a = alpha.clamp(0.0, 1.0);
    color
}

/// A linear-light material colour as GPUI paint, via the sRGB
/// encoding the CPU renderer uses.
fn hsla_of(color: Rgba, alpha: f32) -> Hsla {
    let bgra = color.to_bgra();
    let hex = (u32::from(bgra[2]) << 16) | (u32::from(bgra[1]) << 8) | u32::from(bgra[0]);
    with_alpha(rgb(hex).into(), alpha)
}

/// Vertical gradient, top colour first.
fn gradient(top: Hsla, bottom: Hsla) -> Background {
    linear_gradient(
        180.0,
        linear_color_stop(top, 0.0),
        linear_color_stop(bottom, 1.0),
    )
}

fn bounds_of(origin: Point<Pixels>, rect: Rect, inset: f64) -> Bounds<Pixels> {
    Bounds {
        origin: origin
            + point(
                px((rect.x + inset) as f32),
                px((rect.y + inset) as f32),
            ),
        size: size(
            px((rect.w - 2.0 * inset).max(0.0) as f32),
            px((rect.h - 2.0 * inset).max(0.0) as f32),
        ),
    }
}

fn truncate_to(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn paint_text(
    window: &mut Window,
    cx: &mut App,
    position: Point<Pixels>,
    text: &str,
    font_px: f32,
    color: Hsla,
) {
    if text.is_empty() {
        return;
    }
    let shared: SharedString = text.to_string().into();
    let run = TextRun {
        len: shared.len(),
        font: window.text_style().font(),
        color,
        ..Default::default()
    };
    let line = window
        .text_system()
        .shape_line(shared, px(font_px), &[run], None);
    let _ = line.paint(
        position,
        px(font_px + 4.0),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

fn paint_polygon(
    window: &mut Window,
    origin: Point<Pixels>,
    points: &[MatPoint],
    background: Background,
) {
    if points.len() < 3 {
        return;
    }
    let mut builder = PathBuilder::fill();
    builder.move_to(origin + point(px(points[0].x as f32), px(points[0].y as f32)));
    for vertex in &points[1..] {
        builder.line_to(origin + point(px(vertex.x as f32), px(vertex.y as f32)));
    }
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, background);
    }
}

fn paint_polygon_stroke(
    window: &mut Window,
    origin: Point<Pixels>,
    points: &[MatPoint],
    color: Hsla,
) {
    if points.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::stroke(px(1.0));
    builder.move_to(origin + point(px(points[0].x as f32), px(points[0].y as f32)));
    for vertex in &points[1..] {
        builder.line_to(origin + point(px(vertex.x as f32), px(vertex.y as f32)));
    }
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn rect_corners(rect: Rect) -> [MatPoint; 4] {
    [
        MatPoint::new(rect.x, rect.y),
        MatPoint::new(rect.x + rect.w, rect.y),
        MatPoint::new(rect.x + rect.w, rect.y + rect.h),
        MatPoint::new(rect.x, rect.y + rect.h),
    ]
}

fn paint_label(tile: &Tile, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    if tile.rect.w > 72.0 && tile.rect.h > 34.0 {
        let max_chars = (tile.rect.w / 7.0) as usize;
        let color = with_alpha(rgb(0xf8fafc).into(), 0.95 * tile.alpha);
        paint_text(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 7.0), px(tile.rect.y as f32 + 5.0)),
            &truncate_to(&tile.label, max_chars),
            13.0,
            color,
        );
        paint_text(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 7.0), px(tile.rect.y as f32 + 23.0)),
            &size_text(tile.bytes),
            11.0,
            with_alpha(rgb(0xe2e8f0).into(), 0.75 * tile.alpha),
        );
    }
}

/// A folder frame: near-black gradient, rim, and the head band
/// with its title. Children paint over the interior afterwards
/// (frames precede children in the tile list).
fn paint_frame(
    tile: &Tile,
    mode: MaterialMode,
    origin: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let rim = bounds_of(origin, tile.rect, 0.0);
    window.paint_quad(
        fill(rim, with_alpha(rgb(0x475569).into(), 0.35 * tile.alpha)).corner_radii(px(6.0)),
    );
    let body = bounds_of(origin, tile.rect, 1.0);
    if body.size.width <= px(0.0) || body.size.height <= px(0.0) {
        return;
    }
    let background = if mode == MaterialMode::Liquid {
        let stops = glass_stops(GLASS_TINT);
        gradient(
            hsla_of(stops[0].color.scaled(0.55), tile.alpha),
            hsla_of(stops[2].color.scaled(0.55), tile.alpha),
        )
    } else {
        gradient(
            with_alpha(rgb(0x141c2c).into(), tile.alpha),
            with_alpha(rgb(0x070b14).into(), tile.alpha),
        )
    };
    window.paint_quad(fill(body, background).corner_radii(px(5.0)));
    if tile.head_height > 0.0 {
        let head = Rect::new(tile.rect.x, tile.rect.y, tile.rect.w, tile.head_height);
        window.paint_quad(
            fill(
                bounds_of(origin, head, 1.0),
                gradient(
                    with_alpha(rgb(0xe7e5e4).into(), 0.08 * tile.alpha),
                    with_alpha(rgb(0xe7e5e4).into(), 0.02 * tile.alpha),
                ),
            )
            .corner_radii(px(5.0)),
        );
        let (font_px, alpha) = if tile.depth == 0 {
            (12.5, 0.92)
        } else {
            (11.0, 0.62)
        };
        let title = if tile.rect.w > 170.0 {
            format!("{}  ·  {}", tile.label, size_text(tile.bytes))
        } else {
            tile.label.clone()
        };
        paint_text(
            window,
            cx,
            origin
                + point(
                    px(tile.rect.x as f32 + 8.0),
                    px(tile.rect.y as f32 + (tile.head_height as f32 - font_px) * 0.5),
                ),
            &truncate_to(&title, (tile.rect.w / 6.5) as usize),
            font_px,
            with_alpha(rgb(0xe7e5e4).into(), alpha * tile.alpha),
        );
    }
}

/// A liquid vessel: glass gradient, wavy liquid surface with the
/// skin strip and depth gradient, highlight streak and rim. A
/// dry tile is tinted glass with a faint streak. This is the
/// CPU approximation of the upstream shader material.
fn paint_vessel(tile: &Tile, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let body = bounds_of(origin, tile.rect, 1.0);
    if body.size.width <= px(0.0) || body.size.height <= px(0.0) {
        return;
    }
    let tint = match &tile.target {
        TileTarget::File(name, _, _, _) => dry_tint(name),
        _ => GLASS_TINT,
    };
    let stops = glass_stops(tint);
    window.paint_quad(
        fill(
            body,
            gradient(
                hsla_of(stops[0].color, tile.alpha),
                hsla_of(stops[2].color, tile.alpha),
            ),
        )
        .corner_radii(px(4.0)),
    );
    let rect = Rect::new(
        tile.rect.x + 1.0,
        tile.rect.y + 1.0,
        (tile.rect.w - 2.0).max(0.0),
        (tile.rect.h - 2.0).max(0.0),
    );
    let vessel = Vessel::with_level(rect.w, rect.h, tile.level);
    if tile.level > 0.001 && vessel.depth > 0.5 {
        let steps = ((rect.w / 14.0) as usize).clamp(2, 24);
        let stirred = tile.wave.iter().any(|amp| *amp != 0.0);
        let surface: Vec<MatPoint> = (0..=steps)
            .map(|step| {
                let x = rect.w * step as f64 / steps as f64;
                let wave = if stirred {
                    wave_y(x, rect.w, tile.wave)
                } else {
                    stir_wave_y(x, rect.w, tile.stir.max(0.15))
                };
                MatPoint::new(
                    rect.x + x,
                    (rect.y + vessel.surface_y + wave)
                        .clamp(rect.y + 1.0, rect.y + rect.h - 1.0),
                )
            })
            .collect();
        let mut body_points = surface.clone();
        body_points.push(MatPoint::new(rect.x + rect.w, rect.y + rect.h));
        body_points.push(MatPoint::new(rect.x, rect.y + rect.h));
        let reach = liquid_reach(rect.h as f32);
        paint_polygon(
            window,
            origin,
            &body_points,
            gradient(
                hsla_of(liquid_color(0.0, reach).plus(skin_glow(0.0)), tile.alpha),
                hsla_of(liquid_color(vessel.depth as f32, reach), tile.alpha),
            ),
        );
        // Skin strip: the far surface band, one lip above the front.
        let mut skin: Vec<MatPoint> = surface
            .iter()
            .map(|point| MatPoint::new(point.x, (point.y - vessel.lip).max(rect.y + 1.0)))
            .collect();
        skin.extend(surface.iter().rev().copied());
        paint_polygon(
            window,
            origin,
            &skin,
            gradient(
                hsla_of(skin_color(0.0), tile.alpha),
                hsla_of(skin_color(1.0), tile.alpha),
            ),
        );
        if rect.w > 24.0 && vessel.depth > 18.0 {
            let streak = Rect::new(
                rect.x + 6.0,
                rect.y + vessel.surface_y + 5.0,
                3.0,
                vessel.depth - 10.0,
            );
            window.paint_quad(
                fill(
                    bounds_of(origin, streak, 0.0),
                    with_alpha(rgb(0xffffff).into(), 0.10 * tile.alpha),
                )
                .corner_radii(px(2.0)),
            );
        }
    } else if rect.w > 24.0 && rect.h > 18.0 {
        // Dry glass: a faint highlight streak down the vessel.
        let streak = Rect::new(rect.x + 6.0, rect.y + 5.0, 3.0, rect.h - 10.0);
        window.paint_quad(
            fill(
                bounds_of(origin, streak, 0.0),
                with_alpha(rgb(0xffffff).into(), 0.06 * tile.alpha),
            )
            .corner_radii(px(2.0)),
        );
    }
    paint_polygon_stroke(
        window,
        origin,
        &rect_corners(rect),
        with_alpha(rgb(0xe7e5e4).into(), 0.18 * tile.alpha),
    );
    paint_label(tile, origin, window, cx);
}

/// The 3D cutaway: detail-layout cells as extruded slabs, one
/// layer per frame depth, sides shaded under their roofs. Painted
/// layer by layer so a deeper layer's sides cover the roof below.
fn paint_tiles_3d(tiles: &[Tile], origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let layers = tiles
        .iter()
        .map(|tile| tile.depth as usize + 1)
        .max()
        .unwrap_or(0);
    for layer in 0..layers {
        for tile in tiles.iter().filter(|tile| tile.depth as usize == layer) {
            let Some(faces) = tile.faces else {
                continue;
            };
            for (face, polygon) in [
                (FaceKind::SideB, faces.side_b),
                (FaceKind::SideA, faces.side_a),
            ] {
                let color = hsla_of(
                    Rgba::from_hex(tile.hex).scaled(face_shade(face)),
                    tile.alpha,
                );
                paint_polygon(window, origin, &polygon, color.into());
            }
        }
        for tile in tiles.iter().filter(|tile| tile.depth as usize == layer) {
            let Some(faces) = tile.faces else {
                continue;
            };
            let color = hsla_of(
                Rgba::from_hex(tile.hex).scaled(face_shade(FaceKind::Roof)),
                tile.alpha,
            );
            paint_polygon(window, origin, &faces.roof, color.into());
            if tile.selected {
                paint_polygon_stroke(
                    window,
                    origin,
                    &faces.roof,
                    with_alpha(rgb(0xf8fafc).into(), tile.alpha),
                );
            }
            let roof_w = faces.roof.iter().map(|p| p.x).fold(f64::MIN, f64::max)
                - faces.roof.iter().map(|p| p.x).fold(f64::MAX, f64::min);
            let roof_h = faces.roof.iter().map(|p| p.y).fold(f64::MIN, f64::max)
                - faces.roof.iter().map(|p| p.y).fold(f64::MAX, f64::min);
            if roof_w > 72.0 && roof_h > 26.0 {
                let at = origin
                    + point(
                        px(faces.roof[0].x as f32 + 6.0),
                        px(faces.roof[0].y as f32 + 4.0),
                    );
                paint_text(
                    window,
                    cx,
                    at,
                    &truncate_to(&tile.label, (roof_w / 7.0) as usize),
                    12.0,
                    with_alpha(rgb(0xf8fafc).into(), 0.95 * tile.alpha),
                );
                if roof_h > 44.0 {
                    paint_text(
                        window,
                        cx,
                        at + point(px(0.0), px(17.0)),
                        &size_text(tile.bytes),
                        11.0,
                        with_alpha(rgb(0xe2e8f0).into(), 0.75 * tile.alpha),
                    );
                }
            }
        }
    }
}

fn paint_tiles(
    tiles: &[Tile],
    mode: MaterialMode,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let origin: Point<Pixels> = bounds.origin;
    if mode == MaterialMode::ThreeD {
        paint_tiles_3d(tiles, origin, window, cx);
        return;
    }
    for tile in tiles {
        if tile.rect.w <= 0.0 || tile.rect.h <= 0.0 {
            continue;
        }
        if tile.selected {
            window.paint_quad(
                fill(
                    bounds_of(origin, tile.rect, 0.0),
                    with_alpha(rgb(0xf8fafc).into(), tile.alpha),
                )
                .corner_radii(px(4.0)),
            );
        }
        if tile.is_group {
            paint_frame(tile, mode, origin, window, cx);
        } else if mode == MaterialMode::Liquid {
            paint_vessel(tile, origin, window, cx);
        } else {
            let body = bounds_of(origin, tile.rect, 1.0);
            if body.size.width <= px(0.0) || body.size.height <= px(0.0) {
                continue;
            }
            window.paint_quad(
                fill(body, with_alpha(tile.color, tile.alpha)).corner_radii(px(3.0)),
            );
            paint_label(tile, origin, window, cx);
        }
    }
}

pub fn run(root_path: PathBuf) {
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| {
                        let view = LeechView::new(root_path, cx);
                        view.focus_handle.focus(window, cx);
                        view
                    })
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
