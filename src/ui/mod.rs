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
    FocusHandle, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Hsla, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point,
    QuitMode, Render, SharedString, Stateful, TextAlign, TextRun, Window, WindowBounds,
    WindowOptions, canvas, div, fill, linear_color_stop, linear_gradient, point, px, rgb, size,
};

use crate::engine::classify::{KINDS, Kind};
use crate::engine::cleanup::{Selection, SortOrder, page_count, sort_items};
use crate::engine::filter::{AGE_LABELS, Filter, SIZE_LABELS};
use crate::engine::flow::{LiquidMotion, SpreadMotion, TileMotion};
use crate::engine::format::{age_text, count_text, size_text};
use crate::engine::frames::{FrameCell, FrameOptions, hit_test, layout_frames};
use crate::engine::inspect::{Inspect, inspect_file, inspect_item, inspect_node, item_title};
use crate::engine::material::{
    BG_HEX, BONE_HEX, BoxFaces, CATEGORY_FROM_HEX, CATEGORY_TO_HEX, DEFAULT_TURN, FRESH_HEX,
    FaceKind, GLASS_TINT, LIFTED_HEX, MaterialMode, PILL_ON_HEX, PILL_ON_HOVER_HEX,
    Point as MatPoint, Rgba, SEARCH_BORDER_HEX, SOLID_HEX, TUBE_BORDER_HEX, TUBE_KEEP_HEX,
    TUBE_RED_HEX, Vessel, clamp_range, clamp_turn, drop_outline, dry_tint, extrude_polygon,
    face_shade, glass_stops, hit_test_boxes, layer_projection, layer_target, liquid_color,
    liquid_reach, marble_vein, seed_of, skin_color, skin_glow, stir_wave_y, vein_path,
    vein_polyline, wave_y,
};
use crate::engine::menu_summary::{clear_summary, save_summary, summary_for_disk};
use crate::engine::scan::{Disk, Node, ProgressFn, scan_with};
use crate::engine::trash::{
    ManualItem, ManualNode, can_trash, manual_selection_conflicts, manual_trash_eligibility,
    move_manual_selection, move_selection,
};
use crate::engine::treemap::{Rect, squarify};
use crate::engine::updates::{
    COMMAND_INSTALL, COMMAND_RESTART, Config as UpdateConfig, Policy as UpdatePolicy,
    RestartOutcome, Status as UpdateState, SystemReleaseSource, SystemRunner, Updater,
    load_default_auto_updates, load_default_cache, now_unix as update_now_unix, record_check,
    run_check, save_default_auto_updates, save_default_cache, should_check, update_panel,
};
use crate::engine::worktrees::{Review, SystemGh, SystemGit, review_tree_online};
use crate::volumes::{Space, Volume, list_volumes, space_of, validate_mount};

const HEADER_H: f32 = 52.0;
const TOOLBAR_H: f32 = 48.0;
const VOLUMES_H: f32 = 36.0;
const FOOTER_H: f32 = 40.0;
const SIDEBAR_W: f32 = 340.0;
/// Bundled custom fonts (see `crate::fonts`): Source Serif 4
/// Display for wordmark/total/hero numbers, Inter for UI text.
/// Registered with the GPUI text system in `run`; no system-font
/// dependence for primary text on any platform.
const SERIF_FAMILY: &str = crate::fonts::SERIF_FAMILY;
const SANS_FAMILY: &str = crate::fonts::SANS_FAMILY;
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
    #[allow(dead_code)]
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
    /// A cleanup item tile (hero label when large).
    is_item: bool,
    /// Hero title (parent path relative to the root) and detail
    /// (`node_modules · today`) for large item tiles.
    hero_title: String,
    hero_detail: String,
    /// 3D nav-chain layer (0 in flat/liquid and matches-only).
    layer: usize,
    /// The tile the next 3D layer descends into (stream anchor).
    branch: bool,
    /// Hovered tile: veins lit (upstream hover lighting).
    lit: bool,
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
    hover_path: Option<PathBuf>,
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
    /// Update state machine (wave-6 engine); the panel overlay
    /// renders its snapshot. Shared with fetch/install threads.
    updater: Arc<Updater>,
    update_open: bool,
    /// Automatic-updates opt-in; default OFF until the user
    /// checks the panel box (persisted by the engine).
    update_auto: bool,
    /// Daily throttle gate for the automatic check, read once
    /// at launch so a deferred automatic install stays armed.
    update_auto_due: bool,
    /// A fetch/install thread is running for the updater.
    update_work: bool,
    /// Bumped on cancel so a late fetch result is discarded.
    update_gen: u64,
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
    tile_motion: HashMap<(usize, PathBuf), TileMotion>,
    /// Per-vessel liquid spring state, keyed by layer + path.
    liquid_motion: HashMap<(usize, PathBuf), LiquidMotion>,
    /// Last animation frame instant, for `dt`.
    last_frame: Option<Instant>,
    /// A folder drag is hovering the map (drop highlight).
    drop_hover: bool,
    /// 3D footer toggles: detail frames per layer, 1 GB+ files.
    flow_detail: bool,
    flow_large: bool,
    /// 3D replay clock (upstream Flow.clock): advances unless
    /// paused, drives the stream; Replay folds and reopens.
    flow_clock: f64,
    flow_paused: bool,
    flow_replay: bool,
    /// Breadcrumb choice in 3D: single overview layer until
    /// Trace path resumes the nav chain.
    flow_overview: bool,
    /// (name, bytes) per 3D nav-chain layer, for LEVEL labels.
    layer_roots: Vec<(String, u64)>,
    /// Seconds the last finished scan took (footer "N files in X s").
    scan_seconds: f64,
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

/// Upstream `control` pill: semibold 12pt bone, selected fill
/// `0x513339`, hover `0x624046` / lifted solid.
fn button(id: impl Into<ElementId>, label: String, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .text_size(px(12.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(with_alpha(
            rgb(BONE_HEX).into(),
            if active { 1.0 } else { 0.75 },
        ))
        .bg(rgb(if active { PILL_ON_HEX } else { SOLID_HEX }))
        .cursor_pointer()
        .hover(move |style| {
            style
                .bg(rgb(if active {
                    PILL_ON_HOVER_HEX
                } else {
                    LIFTED_HEX
                }))
                .text_color(rgb(BONE_HEX))
        })
        .child(label)
}

/// Bone at `alpha`, for secondary text.
fn bone(alpha: f32) -> Hsla {
    with_alpha(rgb(BONE_HEX).into(), alpha)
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
            hover_path: None,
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
            updater: Arc::new(Updater::new(UpdateConfig::default())),
            update_open: false,
            update_auto: load_default_auto_updates(),
            update_auto_due: should_check(load_default_cache().last_check_unix, update_now_unix()),
            update_work: false,
            update_gen: 0,
            menu: None,
            mode: MaterialMode::Liquid,
            spread: SpreadMotion::default(),
            turn: DEFAULT_TURN,
            cells: Vec::new(),
            tile_motion: HashMap::new(),
            liquid_motion: HashMap::new(),
            last_frame: None,
            drop_hover: false,
            flow_detail: true,
            flow_large: false,
            flow_clock: 0.0,
            flow_paused: false,
            flow_replay: false,
            flow_overview: false,
            layer_roots: Vec::new(),
            scan_seconds: 0.0,
            turn_drag: None,
            focus_handle: cx.focus_handle(),
        };
        view.start_scan(cx);
        // Automatic check only when opted in (default OFF) and
        // the daily throttle allows; poll starts it if due.
        view.poll_updates(cx);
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

        let scan_started = Instant::now();
        let slot: Arc<Mutex<Option<Disk>>> = Arc::new(Mutex::new(None));
        let done = Arc::new(AtomicBool::new(false));
        // Display root stays as chosen ("/" = This Mac); the
        // scan itself walks the real root (data volume on macOS).
        let root = crate::platform::real_root(&self.root_path);
        let thread_slot = slot.clone();
        let thread_done = done.clone();
        std::thread::spawn(move || {
            let progress_slot = thread_slot.clone();
            let progress: ProgressFn = Arc::new(move |disk: Disk| {
                if let Ok(mut slot) = progress_slot.lock() {
                    *slot = Some(disk);
                }
            });
            // A scan panic must end the scan, not hang the UI
            // polling forever with scanning=true.
            let disk = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scan_with(&root, cancel, Some(progress))
            }));
            if let Ok(disk) = disk
                && let Ok(mut slot) = thread_slot.lock()
            {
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
                            this.scan_seconds = scan_started.elapsed().as_secs_f64();
                            if let Some(disk) = &this.disk {
                                this.selection.retain_existing(&disk.items);
                                // Menu-bar summary: only a finished
                                // This Mac scan replaces the estimate
                                // (engine gates scope + support dir).
                                if !disk.cancelled
                                    && let Some(home) = crate::platform::home_dir()
                                    && let Some(summary) = summary_for_disk(
                                        disk,
                                        space_of(&disk.root.path).free,
                                        now_secs(),
                                    )
                                {
                                    let _ = save_summary(&home, &summary);
                                }
                            }
                            // Busy may have deferred an automatic
                            // install; re-poll now the scan ended.
                            this.poll_updates(cx);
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
        self.hover_path = None;
        self.flow_overview = false;
        self.flow_replay = false;
        self.layer_roots.clear();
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
        // Disk paths live under the real root (data volume for
        // This Mac); the stack keeps those paths so current()
        // matches children, while root_path stays the display root.
        let scan_root = crate::platform::real_root(&self.root_path);
        if let Ok(relative) = path.strip_prefix(&scan_root) {
            let mut stack = Vec::new();
            let mut at = scan_root;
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
                if moved > 0
                    && let Some(home) = crate::platform::home_dir()
                {
                    // The stored estimate must not outlive cleanup.
                    clear_summary(&home);
                }
                this.selection.clear();
                this.view = View::Map;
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
                if moved > 0
                    && let Some(home) = crate::platform::home_dir()
                {
                    clear_summary(&home);
                }
                this.space = space_of(&this.root_path);
                this.start_scan(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Whether work that defers automatic install/restart is
    /// running (upstream Policy.busy).
    fn update_busy(&self) -> bool {
        self.scanning || self.busy || self.checking
    }

    /// Advance the updater policy and drive any work it starts:
    /// an automatic check (opt-in + daily throttle) or a deferred
    /// automatic install once idle. Manual actions call the same
    /// spawn helpers directly.
    fn poll_updates(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.updater.poll(UpdatePolicy {
            automatic: self.update_auto && self.update_auto_due,
            busy: self.update_busy(),
        });
        match snapshot.status {
            UpdateState::Checking => self.spawn_update_check(cx),
            UpdateState::Installing => self.spawn_update_install(cx),
            _ => {}
        }
    }

    /// Fetch the latest release off-thread into the updater.
    /// Cancellation is real: `cancel_update` bumps the generation
    /// and cancels the state machine, so a late result is
    /// discarded instead of completing the check.
    fn spawn_update_check(&mut self, cx: &mut Context<Self>) {
        if self.update_work {
            return;
        }
        self.update_work = true;
        let generation = self.update_gen;
        let updater = self.updater.clone();
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_spawn(async move {
                    let exe = std::env::current_exe().unwrap_or_default();
                    run_check(&updater, &SystemReleaseSource, &SystemRunner, &exe)
                })
                .await;
            this.update(cx, |this, cx| {
                this.update_work = false;
                if generation == this.update_gen {
                    // Persist the daily throttle + seen version.
                    let mut cache = load_default_cache();
                    record_check(
                        &mut cache,
                        &crate::engine::updates::UpdateCheck {
                            status: match snapshot.status {
                                UpdateState::Available => snapshot
                                    .release
                                    .clone()
                                    .map(crate::engine::updates::UpdateStatus::Available)
                                    .unwrap_or(crate::engine::updates::UpdateStatus::Unknown),
                                UpdateState::Current => {
                                    crate::engine::updates::UpdateStatus::Current
                                }
                                _ => crate::engine::updates::UpdateStatus::Unknown,
                            },
                            checked_at_unix: update_now_unix(),
                        },
                    );
                    save_default_cache(&cache);
                    this.poll_updates(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run the provider install off-thread (Homebrew upgrade;
    /// a Direct copy starts Installing and waits for its
    /// provider, which this port does not have yet).
    fn spawn_update_install(&mut self, cx: &mut Context<Self>) {
        if self.update_work {
            return;
        }
        self.update_work = true;
        let updater = self.updater.clone();
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                // install() already ran via poll/manual action;
                // install_with re-checks and refuses if not
                // installable, so drive completion directly for
                // the Homebrew argv through the engine helper by
                // re-entering install_with only when still
                // Available. In Installing state, run the upgrade
                // argv the snapshot authorizes.
                let snapshot = updater.snapshot();
                if snapshot.status == UpdateState::Installing
                    && let (Some(kind), crate::engine::updates::Installation::Homebrew(_)) =
                        (snapshot.homebrew_kind, snapshot.installation)
                {
                    let token = match kind {
                        crate::engine::updates::HomebrewKind::Formula => {
                            crate::engine::updates::FORMULA
                        }
                        crate::engine::updates::HomebrewKind::Cask => crate::engine::updates::CASK,
                    };
                    let argv = crate::engine::updates::brew_upgrade_argv(kind, token);
                    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                    let result =
                        match crate::engine::updates::CommandRunner::run(&SystemRunner, &refs) {
                            Ok(output) if output.success() => Ok(()),
                            _ => Err(crate::engine::updates::ErrorKind::Upgrade),
                        };
                    updater.complete_install(result);
                    // Direct: no Sparkle provider in this port;
                    // stays Installing (panel says keep Leech open).
                }
            })
            .await;
            this.update(cx, |this, cx| {
                this.update_work = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open the updates panel; start a manual check unless a
    /// result is already waiting (available/installing/restart).
    fn open_updates(&mut self, cx: &mut Context<Self>) {
        self.update_open = true;
        match self.updater.snapshot().status {
            UpdateState::Available
            | UpdateState::Installing
            | UpdateState::RestartRequired
            | UpdateState::Restarting
            | UpdateState::Checking => {}
            _ => {
                if self.updater.check() {
                    self.spawn_update_check(cx);
                }
            }
        }
        cx.notify();
    }

    /// Cancel an in-flight check (refused while installing, by
    /// the engine). The fetch thread's result is discarded via
    /// the generation bump.
    fn cancel_update(&mut self, cx: &mut Context<Self>) {
        if self.updater.cancel() {
            self.update_gen += 1;
        }
        cx.notify();
    }

    /// Panel primary action: Install or Restart, busy-gated by
    /// the engine (install refused, restart vetoed while busy).
    fn update_primary(&mut self, cx: &mut Context<Self>) {
        let busy = self.update_busy();
        let snapshot = self.updater.snapshot();
        let panel = update_panel(&snapshot, busy);
        if panel.command == COMMAND_INSTALL {
            if self.updater.install(busy) {
                self.spawn_update_install(cx);
            }
        } else if panel.command == COMMAND_RESTART {
            match self.updater.restart(busy) {
                RestartOutcome::Homebrew(request) => {
                    // Relaunch the (upgraded) executable, then
                    // settle the single-use quit request.
                    let relaunched = std::env::current_exe()
                        .ok()
                        .and_then(|exe| {
                            std::process::Command::new(exe)
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .spawn()
                                .ok()
                        })
                        .is_some();
                    if request.finish_with(true, relaunched) {
                        cx.quit();
                    } else {
                        self.note =
                            Some("Leech could not restart. Reopen it manually.".to_string());
                    }
                }
                RestartOutcome::Direct => {
                    // No provider quit event in this port;
                    // relaunch directly like Homebrew.
                    if let Ok(exe) = std::env::current_exe()
                        && std::process::Command::new(exe).spawn().is_ok()
                    {
                        cx.quit();
                    }
                }
                RestartOutcome::Vetoed => {
                    self.note = Some(
                        "Finish the scan, worktree check or cleanup before restarting.".to_string(),
                    );
                }
                RestartOutcome::NotReady | RestartOutcome::Failed(_) => {}
            }
        }
        cx.notify();
    }

    /// Opt-in checkbox: persist, tell the state machine (opting
    /// out cancels a pending automatic check / deferred install),
    /// and poll so opting in can start a due check.
    fn set_update_auto(&mut self, automatic: bool, cx: &mut Context<Self>) {
        self.update_auto = automatic;
        if automatic {
            self.update_auto_due = true;
        }
        save_default_auto_updates(automatic);
        self.updater.set_automatic(automatic);
        self.poll_updates(cx);
        cx.notify();
    }

    /// Show in Menu Bar (macOS): opting in creates the support
    /// directory the summary save is gated on, then spawns this
    /// executable as the menu-bar helper.
    fn show_in_menu_bar(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_os = "macos"))]
        {
            cx.notify();
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = crate::platform::home_dir() {
            let _ = crate::engine::menu_summary::prepare_support_dir(&home);
        }
        #[cfg(target_os = "macos")]
        let spawned = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                std::process::Command::new(exe)
                    .arg("--menu-bar")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .ok()
            })
            .is_some();
        #[cfg(target_os = "macos")]
        {
            self.note = Some(if spawned {
                "Menu bar helper started.".to_string()
            } else {
                "Could not start the menu bar helper.".to_string()
            });
        }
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
        self.flow_overview = false;
        self.flow_replay = false;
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
        // Replay clock: folds the cutaway, then reopens it with
        // the clock reset (upstream step_flow). Paused freezes
        // the clock and the stream with it.
        if self.mode == MaterialMode::ThreeD || self.flow_replay {
            if !self.flow_paused {
                self.flow_clock += dt;
                moving = true;
            }
            if self.flow_replay && self.spread.spread <= 0.0 {
                self.flow_replay = false;
                self.spread.open = true;
                self.flow_clock = 0.0;
                moving = true;
            }
        }
        moving
    }

    /// Replay path / Trace path (upstream Msg.Replay): leaving
    /// overview resumes the chain, then fold + reopen.
    fn replay_flow(&mut self, cx: &mut Context<Self>) {
        self.flow_overview = false;
        self.flow_replay = true;
        self.flow_paused = false;
        self.spread.open = false;
        cx.notify();
    }

    fn build_tiles(&mut self, area: Rect) {
        self.tiles.clear();
        self.cells.clear();
        self.layer_roots.clear();
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let node = self.current(&disk);
        let scope = node.path.clone();
        if self.matches_only && self.filter.active() {
            // Matches-only weights direct children by matched
            // bytes; the frame layout has no such weighting, so
            // this keeps the old flat tile list in every material.
            self.layer_roots.push((node.name.clone(), node.bytes));
            self.build_tiles_matched(&disk, node, area);
            let detail = self.paint_mode() == MaterialMode::ThreeD;
            self.apply_motion(area, detail);
            if detail {
                self.extrude_tiles(area);
            }
            return;
        }
        let three_d = self.paint_mode() == MaterialMode::ThreeD;
        let options = if three_d && self.flow_detail {
            FrameOptions::detail()
        } else {
            FrameOptions::default()
        };
        // Nav-chain layers (upstream restack): layer 0 is the
        // shown folder; each next layer is the branch folder the
        // stream descends into, up to three. Flat/liquid and
        // overview keep the single shown-folder layer.
        let mut node_path = scope;
        for layer in 0..3 {
            let Some(layer_node) = find_node(&disk.root, &node_path) else {
                break;
            };
            let root_name = if layer_node.path == disk.root.path
                && cfg!(target_os = "macos")
                && self.root_path == Path::new("/")
            {
                "This Mac".to_string()
            } else if layer_node.name.is_empty() {
                crate::platform::usual_path(&layer_node.path)
                    .to_string_lossy()
                    .into_owned()
            } else {
                layer_node.name.clone()
            };
            self.layer_roots.push((root_name, layer_node.bytes));
            let cells = layout_frames(layer_node, area, options);
            let dim = self.cell_dimming(&disk, &layer_node.path, &cells);
            let mut tiles = self.tiles_from_cells(&disk, &cells, dim, layer);
            // Branch: first depth-0 real cell (largest), as
            // upstream chooses; the stream anchors on it.
            let branch = cells
                .iter()
                .find(|cell| cell.depth == 0 && !cell.is_rest)
                .map(|cell| (cell.path.clone(), cell.is_dir, cell.is_item));
            if let Some((branch_path, _, _)) = &branch {
                for tile in &mut tiles {
                    tile.branch = tile.depth == 0 && tile.path() == Some(branch_path.as_path());
                }
            }
            self.tiles.extend(tiles);
            if layer == 0 && !three_d {
                self.cells = cells;
            }
            if !three_d || self.flow_overview {
                break;
            }
            match branch {
                Some((branch_path, true, false)) if branch_path != node_path => {
                    node_path = branch_path;
                }
                _ => break,
            }
        }
        self.apply_motion(area, three_d);
        if three_d {
            self.extrude_tiles(area);
        } else {
            // Hit testing reads the cells, so keep their rects at
            // the gliding display position, not layout rest.
            for (cell, tile) in self.cells.iter_mut().zip(&self.tiles) {
                cell.rect = tile.rect;
            }
        }
    }

    /// Filter dimming per cell: a cell stays lit when a matched
    /// item is inside it or it sits inside a matched item.
    fn cell_dimming(&self, disk: &Disk, scope: &Path, cells: &[FrameCell]) -> Vec<bool> {
        if !self.filter.active() {
            return vec![false; cells.len()];
        }
        let now = now_secs();
        let mut matched_sorted: Vec<PathBuf> = self
            .filter
            .matched_items(&disk.items, scope, &disk.root.path, now)
            .iter()
            .map(|item| item.path.clone())
            .collect();
        matched_sorted.sort();
        let matched_set: HashSet<&Path> =
            matched_sorted.iter().map(|path| path.as_path()).collect();
        cells
            .iter()
            .map(|cell| !cell.is_rest && !cell_has_match(&cell.path, &matched_sorted, &matched_set))
            .collect()
    }

    /// Tiles for one layer's frame cells. Selected means manual
    /// or bulk-selected (the review inside-band shows both).
    fn tiles_from_cells(
        &self,
        disk: &Disk,
        cells: &[FrameCell],
        dim: Vec<bool>,
        layer: usize,
    ) -> Vec<Tile> {
        let now = now_secs();
        cells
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
                    0x241b1e
                } else if cell.is_item || cell.level() > 0.001 {
                    0x9d0d22
                } else if cell.is_dir || cell.is_rest {
                    GLASS_TINT
                } else {
                    file_color_hex(&cell.name)
                };
                let (hero_title, hero_detail) = if cell.is_item {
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
                    (title, format!("{}  ·  {}", cell.name, age))
                } else {
                    (String::new(), String::new())
                };
                Tile {
                    selected: !cell.is_rest
                        && (self.manual.iter().any(|item| item.path == cell.path)
                            || self.selection.contains(&cell.path)),
                    rect: cell.rect,
                    label: cell.title.clone(),
                    bytes: cell.bytes,
                    color: rgb(hex).into(),
                    hex,
                    target,
                    hover: if cell.is_rest {
                        format!("small files  ·  {}", size_text(cell.bytes))
                    } else {
                        format!(
                            "{}  ·  {}",
                            crate::platform::usual_path(&cell.path).display(),
                            size_text(cell.bytes)
                        )
                    },
                    depth: cell.depth,
                    is_group: cell.is_group,
                    head_height: cell.head_height,
                    kind: cell.kind,
                    level: cell.level(),
                    wave: [0.0; 3],
                    stir: 0.0,
                    alpha: if dim
                        || (self.flow_large
                            && self.paint_mode() == MaterialMode::ThreeD
                            && cell.bytes < 1_000_000_000)
                    {
                        0.3
                    } else {
                        1.0
                    },
                    seen: 1.0,
                    enter_path,
                    faces: None,
                    is_item: cell.is_item,
                    hero_title,
                    hero_detail,
                    layer,
                    branch: false,
                    lit: self.hover_path.as_deref() == Some(cell.path.as_path()),
                }
            })
            .collect()
    }

    /// Project tiles into the 3D cutaway: one layer per frame
    /// depth, root parts at the bottom, deeper cells spread above
    /// them. Bloat slabs extrude taller than dry ones.
    fn extrude_tiles(&mut self, area: Rect) {
        // Nav-chain layers: each layer is one folder's map,
        // descending through its branch tile (upstream restack).
        let layers = self
            .tiles
            .iter()
            .map(|tile| tile.layer + 1)
            .max()
            .unwrap_or(1);
        let ease = self.spread.ease();
        let turn = self.turn;
        for tile in &mut self.tiles {
            let layer = tile.layer;
            let projection = layer_projection(area, layer, layers, ease, turn);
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
                0x9d0d22
            } else {
                GLASS_TINT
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
                SOLID_HEX,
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
                    TileTarget::Dir(path) | TileTarget::File(_, path, _, _) => {
                        self.manual.iter().any(|item| &item.path == path)
                            || self.selection.contains(path)
                    }
                    TileTarget::Rest => false,
                };
                let lit = match &target {
                    TileTarget::Dir(path) | TileTarget::File(_, path, _, _) => {
                        self.hover_path.as_deref() == Some(path.as_path())
                    }
                    TileTarget::Rest => false,
                };
                let enter_path = match &target {
                    TileTarget::Dir(path) => Some(path.clone()),
                    _ => None,
                };
                let hero_title = label.clone();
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
                    is_item: kind.is_some(),
                    hero_title,
                    hero_detail: kind
                        .map(|kind| kind.label().to_string())
                        .unwrap_or_default(),
                    layer: 0,
                    branch: false,
                    lit,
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
        let mut live: HashSet<(usize, PathBuf)> = HashSet::new();
        for tile in &mut self.tiles {
            let Some(path) = tile.path().map(|path| path.to_path_buf()) else {
                continue;
            };
            live.insert((tile.layer, path.clone()));
            let rest = Rect::new(
                tile.rect.x / area.w.max(1.0),
                tile.rect.y / area.h.max(1.0),
                tile.rect.w / area.w.max(1.0),
                tile.rect.h / area.h.max(1.0),
            );
            let motion = self
                .tile_motion
                .entry((tile.layer, path.clone()))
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
                let liquid = self
                    .liquid_motion
                    .entry((tile.layer, path))
                    .or_insert_with(|| LiquidMotion::new(tile.rect.w, tile.rect.h, tile.level));
                liquid.goal = tile.level;
                liquid.width = tile.rect.w.max(1.0);
                liquid.height = tile.rect.h.max(1.0);
                tile.level = liquid.level.clamp(0.0, 1.0);
                tile.wave = liquid.wave;
                tile.stir = liquid.stir;
            }
        }
        self.tile_motion.retain(|key, _| live.contains(key));
        self.liquid_motion.retain(|key, _| live.contains(key));
    }

    fn map_offset_y(&self) -> f64 {
        (HEADER_H + TOOLBAR_H + if self.show_volumes { VOLUMES_H } else { 0.0 }) as f64
    }

    fn tile_at(&self, event_position: Point<Pixels>) -> Option<Tile> {
        // The map sits in the left column, padded 16pt.
        let x = f32::from(event_position.x) as f64 - 16.0;
        let y = f32::from(event_position.y) as f64 - self.map_offset_y();
        if self.paint_mode() == MaterialMode::ThreeD {
            let boxes: Vec<BoxFaces> = self.tiles.iter().filter_map(|tile| tile.faces).collect();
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
        if let Some(path) = tile.path().map(|path| path.to_path_buf()) {
            for ((_, key), liquid) in self.liquid_motion.iter_mut() {
                if *key == path {
                    liquid.splash(tile.rect.w * 0.5, 46.0);
                }
            }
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
        let tile = self.tile_at(event.position);
        let hover = tile.as_ref().map(|tile| tile.hover.clone());
        let hover_path = tile.and_then(|tile| tile.path().map(|path| path.to_path_buf()));
        if hover != self.hover || hover_path != self.hover_path {
            self.hover = hover;
            self.hover_path = hover_path;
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

/// Muted marble tint by extension (upstream `file_tint`).
fn file_color_hex(name: &str) -> u32 {
    dry_tint(name)
}

impl Render for LeechView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bounds = window.bounds();
        let width = f32::from(bounds.size.width);
        let height = f32::from(bounds.size.height);
        let now = now_secs();
        let reviewing = self.view == View::Review;
        let in_cleanup = self.view == View::Cleanup;
        // Left column carries header/tools/map/footer; the 340pt
        // panel runs the full height on the right (upstream
        // PANEL_W/TOP_H/FOOT_H/PAD). Cleanup list takes the column.
        let sidebar_w = if in_cleanup { 0.0 } else { SIDEBAR_W };
        let map_area = Rect::new(
            0.0,
            0.0,
            (width - sidebar_w - 16.0).max(0.0) as f64,
            (height
                - HEADER_H
                - TOOLBAR_H
                - if self.show_volumes { VOLUMES_H } else { 0.0 }
                - FOOTER_H)
                .max(0.0) as f64,
        );
        let animating = self.advance_animations();
        if !in_cleanup {
            self.build_tiles(map_area);
        }
        let fading = self.tiles.iter().any(|tile| tile.seen < 0.999);
        if !in_cleanup && (animating || fading || self.scanning) {
            window.request_animation_frame();
        }
        let paint_mode = self.paint_mode();
        let tiles = self.tiles.clone();
        let layer_roots = self.layer_roots.clone();
        let flow_clock = self.flow_clock;
        let disk = self.disk.clone();
        let scope = disk
            .as_ref()
            .map(|disk| self.current(disk).path.clone())
            .unwrap_or_else(|| self.root_path.clone());

        // Matched items (owned rows for the sidebar checklist),
        // category sums and totals, all scoped to the shown folder.
        let (matched_rows, matched_count, matched_bytes, sums) = match &disk {
            Some(disk) => {
                let mut matched =
                    self.filter
                        .matched_items(&disk.items, &scope, &disk.root.path, now);
                let count = matched.len();
                let bytes: u64 = matched.iter().map(|item| item.bytes).sum();
                sort_items(&mut matched, self.sort);
                let rows: Vec<(PathBuf, String, String, u64, u64, bool)> = matched
                    .iter()
                    .map(|item| {
                        (
                            item.path.clone(),
                            item_title(item, &disk.root.path),
                            item.kind.label().to_string(),
                            item.bytes,
                            item.newest,
                            can_trash(item, &disk.root.path),
                        )
                    })
                    .collect();
                (
                    rows,
                    count,
                    bytes,
                    self.filter
                        .category_sums(&disk.items, &scope, &disk.root.path, now),
                )
            }
            None => (Vec::new(), 0, 0, [(0, 0); 15]),
        };
        let selected_bytes = disk
            .as_ref()
            .map(|disk| self.selection.total_bytes(&disk.items))
            .unwrap_or(0);
        let root_name = if cfg!(target_os = "macos") && self.root_path == Path::new("/") {
            // Display root is This Mac even though the scan walks
            // the data volume.
            "This Mac".to_string()
        } else {
            disk.as_ref()
                .map(|disk| {
                    if disk.root.name.is_empty() {
                        crate::platform::usual_path(&disk.root.path)
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        disk.root.name.clone()
                    }
                })
                .unwrap_or_else(|| self.root_path.to_string_lossy().into_owned())
        };
        let root_bytes = disk.as_ref().map(|disk| disk.root.bytes).unwrap_or(0);
        let scope_bytes = disk
            .as_ref()
            .map(|disk| self.current(disk).bytes)
            .unwrap_or(0);

        // Breadcrumb: root, then the stack; current semibold,
        // separators bone at 0.3 (upstream path_links).
        let mut crumbs: Vec<(String, usize)> = vec![(root_name.clone(), 0)];
        for (depth, path) in self.stack.iter().enumerate() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            crumbs.push((name, depth + 1));
        }
        let crumb_count = crumbs.len();
        let crumb_elements: Vec<AnyElement> = crumbs
            .into_iter()
            .flat_map(|(label, depth)| {
                let current = depth + 1 == crumb_count;
                let separator: AnyElement = div()
                    .text_size(px(15.0))
                    .text_color(bone(0.3))
                    .child(if depth == 0 { "" } else { "›" })
                    .into_any_element();
                let crumb: AnyElement = div()
                    .id(("crumb", depth))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_size(px(15.0))
                    .font_weight(if current {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(bone(if current { 0.95 } else { 0.78 }))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(LIFTED_HEX)).text_color(rgb(BONE_HEX)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.stack.truncate(depth);
                        this.inspect = None;
                        this.hover = None;
                        this.hover_path = None;
                        this.page = 0;
                        this.view = View::Map;
                        if this.mode == MaterialMode::ThreeD || this.flow_replay {
                            this.flow_overview = true;
                        }
                        cx.notify();
                    }))
                    .child(label)
                    .into_any_element();
                [separator, crumb]
            })
            .collect();

        let search_label = if self.filter.query.is_empty() {
            if self.search_focused {
                "|".to_string()
            } else if self.filter.trees {
                "Search worktree paths".to_string()
            } else {
                "Search cleanup paths or categories".to_string()
            }
        } else if self.search_focused {
            format!("{}|", self.filter.query)
        } else {
            self.filter.query.clone()
        };
        let filter_active = self.filter.active() || self.matches_only;

        // Header: drop logo, serif wordmark, crumbs, navigation,
        // Flat | 3D | Rescan at the map's right edge.
        let header = div()
            .h(px(HEADER_H))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div().w(px(30.0)).h(px(34.0)).child(
                    canvas(
                        |_bounds, _window, _cx| {},
                        move |bounds, _state, window, _cx| {
                            paint_drop_logo(bounds, None, window);
                        },
                    )
                    .size_full(),
                ),
            )
            .child(
                div()
                    .font_family(SERIF_FAMILY)
                    .text_size(px(32.0))
                    .text_color(rgb(BONE_HEX))
                    .child("Leech"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_1()
                    .overflow_hidden()
                    .children(crumb_elements),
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
                .w(px(76.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.show_volumes = !this.show_volumes;
                    if this.show_volumes {
                        this.volumes = list_volumes();
                    }
                    cx.notify();
                })),
            )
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
                .w(px(if cfg!(target_os = "macos") {
                    76.0
                } else {
                    52.0
                }))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if cfg!(target_os = "macos") {
                        this.set_root(PathBuf::from("/"), cx);
                    } else if let Some(home) = crate::platform::home_dir() {
                        this.set_root(home, cx);
                    }
                })),
            )
            .child(
                button("open-folder", "Folder…".to_string(), false)
                    .w(px(70.0))
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.pick_folder(cx);
                    })),
            )
            .child(
                button(
                    "mode-flat",
                    "Flat".to_string(),
                    paint_mode != MaterialMode::ThreeD,
                )
                .w(px(52.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_mode(MaterialMode::Liquid, cx);
                })),
            )
            .child(
                button(
                    "mode-3d",
                    "3D".to_string(),
                    paint_mode == MaterialMode::ThreeD,
                )
                .w(px(60.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_mode(MaterialMode::ThreeD, cx);
                })),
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
                .w(px(72.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.start_scan(cx);
                })),
            )
            .children(self.scanning.then(|| {
                button("cancel-scan", "Cancel".to_string(), false).on_click(cx.listener(
                    |this, _event, _window, cx| {
                        this.cancel_scan(cx);
                    },
                ))
            }));

        // Tools row: search pill left, All files | Matches only right.
        let toolbar = div()
            .h(px(TOOLBAR_H))
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .pb_2()
            .child(
                div()
                    .id("search")
                    .w(px(372.0))
                    .h(px(32.0))
                    .flex()
                    .items_center()
                    .px_3()
                    .rounded_lg()
                    .bg(rgb(SOLID_HEX))
                    .border_1()
                    .border_color(rgb(if self.search_focused {
                        0x98515a
                    } else {
                        SEARCH_BORDER_HEX
                    }))
                    .cursor_pointer()
                    .text_size(px(13.0))
                    .text_color(bone(
                        if self.filter.query.is_empty() && !self.search_focused {
                            0.64
                        } else {
                            1.0
                        },
                    ))
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.search_focused = true;
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child(search_label),
            )
            .children(filter_active.then(|| {
                button("reset-filters", "Reset".to_string(), false)
                    .h(px(30.0))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.filter.reset();
                        this.matches_only = false;
                        this.page = 0;
                        this.selection.clear();
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .child(
                div()
                    .w(px(190.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .p(px(3.0))
                    .rounded(px(8.0))
                    .bg(rgb(SOLID_HEX))
                    .child(
                        button("all-files", "All files".to_string(), !self.matches_only)
                            .w(px(80.0))
                            .h(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.matches_only = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        button(
                            "matches-only",
                            "Matches only".to_string(),
                            self.matches_only,
                        )
                        .w(px(104.0))
                        .h(px(26.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.matches_only = true;
                                cx.notify();
                            },
                        )),
                    ),
            );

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
                .overflow_hidden()
                .children(buttons)
        });

        // Updates panel overlay (replaces the old banner):
        // heading/detail/notes from the engine panel, Install or
        // Restart primary, Cancel while checking, opt-in box.
        let update_snapshot = self.updater.snapshot();
        let update_busy = self.update_busy();
        let update_overlay: Option<AnyElement> = self.update_open.then(|| {
            let panel = update_panel(&update_snapshot, update_busy);
            let checking = update_snapshot.status == UpdateState::Checking;
            let url = panel.url.clone();
            let primary = if panel.command == COMMAND_INSTALL {
                Some("Install Update")
            } else if panel.command == COMMAND_RESTART {
                Some("Restart")
            } else {
                None
            };
            let show_opt_in = panel.can_opt_in || self.update_auto;
            let auto = self.update_auto;
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(with_alpha(rgb(BG_HEX).into(), 0.72))
                .child(
                    div()
                        .w(px(450.0))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p(px(22.0))
                        .rounded(px(16.0))
                        .bg(rgb(0x201a1d))
                        .border_1()
                        .border_color(rgb(TUBE_BORDER_HEX))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .child(
                                    div().w(px(34.0)).h(px(39.0)).child(
                                        canvas(
                                            |_bounds, _window, _cx| {},
                                            move |bounds, _state, window, _cx| {
                                                paint_drop_logo(bounds, None, window);
                                            },
                                        )
                                        .size_full(),
                                    ),
                                )
                                .child(
                                    div()
                                        .text_size(px(19.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(panel.heading.clone()),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(bone(0.88))
                                .child(panel.detail.clone()),
                        )
                        .children((!panel.notes.is_empty()).then(|| {
                            div()
                                .id("update-notes")
                                .h(px(155.0))
                                .overflow_y_scroll()
                                .p(px(10.0))
                                .rounded(px(12.0))
                                .bg(rgb(0x161013))
                                .text_size(px(13.0))
                                .text_color(bone(0.9))
                                .child(panel.notes.clone())
                                .into_any_element()
                        }))
                        .children(show_opt_in.then(|| {
                            div()
                                .id("update-auto")
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.set_update_auto(!auto, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(14.0))
                                        .h(px(14.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(3.0))
                                        .border_1()
                                        .border_color(bone(0.7))
                                        .bg(rgb(if auto { FRESH_HEX } else { SOLID_HEX }))
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(if auto { "✓" } else { "" }),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(bone(0.92))
                                        .child("Automatically install updates when Leech is idle"),
                                )
                                .into_any_element()
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .children((!url.is_empty()).then(|| {
                                    button("update-open", "View on GitHub ↗".to_string(), false)
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(
                                            move |_this, _event, _window, _cx| {
                                                let url = url.clone();
                                                std::thread::spawn(move || {
                                                    crate::platform::open_path(
                                                        std::path::Path::new(&url),
                                                    );
                                                });
                                            },
                                        ))
                                        .into_any_element()
                                }))
                                .children(primary.map(|label| {
                                    div()
                                        .id("update-primary")
                                        .h(px(34.0))
                                        .px_4()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(8.0))
                                        .bg(rgb(FRESH_HEX))
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(0xec2a40)))
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.update_primary(cx);
                                        }))
                                        .child(label.to_string())
                                        .into_any_element()
                                }))
                                .children(checking.then(|| {
                                    button("update-cancel", "Cancel".to_string(), false)
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.cancel_update(cx);
                                        }))
                                        .into_any_element()
                                }))
                                .child(div().flex_1())
                                .child(
                                    button("update-close", "Close".to_string(), false)
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.update_open = false;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element()
        });

        // Map canvas with mouse/drop wiring (unchanged behaviour).
        let drop_hover = self.drop_hover;
        let drop_weak = cx.entity().downgrade();
        let map_element = div()
            .flex_1()
            .relative()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.on_click(event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                this.on_hover(event, cx);
            }))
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
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.drop_paths(paths, cx);
            }))
            .drag_over::<ExternalPaths>(move |style, _paths, _window, cx| {
                let weak = drop_weak.clone();
                weak.update(cx, |this, cx| {
                    if !this.drop_hover {
                        this.drop_hover = true;
                        cx.notify();
                    }
                })
                .ok();
                style.bg(rgb(0x2a0d12))
            })
            .on_file_drop_exit(cx.listener(|this, _event, _window, cx| {
                this.drop_hover = false;
                cx.notify();
            }))
            .child(
                canvas(
                    |_bounds, _window, _cx| {},
                    move |bounds, _state, window, cx| {
                        paint_tiles(
                            &tiles,
                            &layer_roots,
                            flow_clock,
                            paint_mode,
                            bounds,
                            window,
                            cx,
                        );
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
                    .border_color(rgb(FRESH_HEX))
                    .into_any_element()
            }));

        // Footer: hint left, files-in-seconds right; 3D controls
        // (Replay/Pause/File detail/1 GB+) drive the replay clock.
        let hint = self
            .note
            .clone()
            .or_else(|| self.hover.clone())
            .unwrap_or_else(|| {
                if paint_mode == MaterialMode::ThreeD {
                    "Drag to turn · Click to select".to_string()
                } else if self.filter.trees {
                    "Worktree sizes include source files. Review each one.".to_string()
                } else if self.matches_only {
                    "Area shows matching folder sizes".to_string()
                } else if self.filter.active() {
                    "Red shows matches in the full folder".to_string()
                } else if reviewing {
                    "Click to select · Double-click a folder to open".to_string()
                } else {
                    "Red is what your tools can build or download again.".to_string()
                }
            });
        let files_text = disk
            .as_ref()
            .map(|disk| {
                format!(
                    "{} files in {:.1} s",
                    count_text(disk.files),
                    self.scan_seconds
                )
            })
            .unwrap_or_else(|| "Scanning…".to_string());
        let footer = div()
            .h(px(FOOTER_H))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .children(
                (paint_mode == MaterialMode::ThreeD && !in_cleanup).then(|| {
                    // Upstream foot: Replay/Trace, Pause/Resume,
                    // File detail, 1 GB+ at fixed widths.
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.0))
                        .child(
                            button(
                                "flow-replay",
                                if self.flow_overview {
                                    "Trace path".to_string()
                                } else {
                                    "Replay path".to_string()
                                },
                                false,
                            )
                            .w(px(86.0))
                            .h(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.replay_flow(cx);
                                },
                            )),
                        )
                        .child(
                            button(
                                "flow-pause",
                                if self.flow_paused {
                                    "Resume".to_string()
                                } else {
                                    "Pause".to_string()
                                },
                                self.flow_paused,
                            )
                            .w(px(64.0))
                            .h(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.flow_paused = !this.flow_paused;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            button("flow-detail", "File detail".to_string(), self.flow_detail)
                                .w(px(80.0))
                                .h(px(26.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.flow_detail = !this.flow_detail;
                                    cx.notify();
                                })),
                        )
                        .child(
                            button("flow-large", "1 GB+".to_string(), self.flow_large)
                                .w(px(56.0))
                                .h(px(26.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.flow_large = !this.flow_large;
                                    cx.notify();
                                })),
                        )
                        .into_any_element()
                }),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.0))
                    .text_color(bone(0.6))
                    .child(hint),
            )
            .children(cfg!(target_os = "macos").then(|| {
                button("menu-bar", "Show in Menu Bar".to_string(), false)
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.show_in_menu_bar(cx);
                    }))
                    .into_any_element()
            }))
            .child(
                button(
                    "updates",
                    if update_snapshot.status == UpdateState::Checking {
                        "Checking…".to_string()
                    } else {
                        "Updates".to_string()
                    },
                    self.update_open
                        || update_snapshot.status == UpdateState::Available
                        || update_snapshot.status == UpdateState::RestartRequired,
                )
                .h(px(26.0))
                .flex()
                .items_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_updates(cx);
                })),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(bone(0.86))
                    .child(files_text),
            );

        // Sidebar bottom: inspect card, largest files (3D), or the
        // bulk-cleanup checklist.
        let sidebar_page = (((height - 660.0) / 36.0) as usize).clamp(1, 6);
        let bottom: AnyElement = if let Some(inspect) = self.inspect.clone() {
            let path = inspect.path.clone();
            let open_path = path.clone();
            let reveal_path = path.clone();
            let copy_path = path.clone();
            let enter_path = path.clone();
            let can_enter = inspect.is_dir && path != scope;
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
                        .text_size(px(12.0))
                        .text_color(bone(0.72))
                        .child(line)
                        .into_any_element()
                })
                .collect(),
                _ => Vec::new(),
            };
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_xl()
                .bg(rgb(SOLID_HEX))
                .border_1()
                .border_color(rgb(TUBE_BORDER_HEX))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(bone(0.72))
                                .child(inspect.kind_label.clone()),
                        )
                        .child(
                            button("inspect-close", "Close".to_string(), false).on_click(
                                cx.listener(|this, _event, _window, cx| {
                                    this.inspect = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(inspect.title.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(bone(0.68))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_start()
                        .child(
                            crate::platform::usual_path(&inspect.path)
                                .to_string_lossy()
                                .into_owned(),
                        ),
                )
                .child(
                    div()
                        .font_family(SERIF_FAMILY)
                        .text_size(px(32.0))
                        .child(size_text(inspect.bytes)),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(bone(0.72))
                        .child(format!("Last change {}", age_text(inspect.age_days))),
                )
                .children((!inspect.status.is_empty()).then(|| {
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(0xffc9c4))
                        .child(inspect.status.clone())
                }))
                .children((!inspect.remedy.is_empty()).then(|| {
                    div()
                        .text_size(px(12.0))
                        .text_color(bone(0.72))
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
                            button("inspect-copy", "Copy Path".to_string(), false).on_click(
                                cx.listener(move |_this, _event, _window, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_path.to_string_lossy().into_owned(),
                                    ));
                                }),
                            ),
                        ),
                )
                .children((inspect.status.starts_with("Linked worktree")).then(|| {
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
        } else if paint_mode == MaterialMode::ThreeD && !self.filter.trees {
            let mut files: Vec<(String, PathBuf, u64, u64)> = Vec::new();
            if let Some(disk) = &disk {
                collect_files_ui(&disk.root, &mut files);
            }
            files.sort_by_key(|file| std::cmp::Reverse(file.2));
            let largest = files.first().map(|file| file.2).unwrap_or(1).max(1);
            let rows: Vec<AnyElement> = files
                .iter()
                .take(sidebar_page + 2)
                .enumerate()
                .map(|(index, (name, path, bytes, modified))| {
                    let (name, path, bytes, modified) =
                        (name.clone(), path.clone(), *bytes, *modified);
                    let inspect_name = name.clone();
                    let ratio = bytes as f32 / largest as f32;
                    div()
                        .id(("largest-file", index))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(SOLID_HEX))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(LIFTED_HEX)))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.inspect = Some(inspect_file(
                                &inspect_name,
                                &path,
                                bytes,
                                modified,
                                now_secs(),
                            ));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(bone(0.86))
                                        .child(size_text(bytes)),
                                ),
                        )
                        .child(
                            div()
                                .h(px(2.0))
                                .w(px(280.0 * ratio))
                                .rounded_full()
                                .bg(rgb(0x915b62)),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if self.flow_large {
                                    "Files ≥ 1 GB"
                                } else {
                                    "Largest files"
                                }),
                        )
                        .child(
                            button("review-folders", "Review folders".to_string(), false).on_click(
                                cx.listener(|this, _event, _window, cx| {
                                    this.view = View::Cleanup;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .children(rows)
                .into_any_element()
        } else {
            let pages = page_count(matched_rows.len(), sidebar_page).max(1);
            let page = self.page.min(pages - 1);
            let start = page * sidebar_page;
            let end = (start + sidebar_page).min(matched_rows.len());
            let rows: Vec<AnyElement> = matched_rows[start..end]
                .iter()
                .enumerate()
                .map(
                    |(index, (path, title, kind_label, bytes, newest, eligible))| {
                        let path = path.clone();
                        let inspect_path = path.clone();
                        let checked = self.selection.contains(&path);
                        let eligible = *eligible;
                        div()
                            .id(("check-row", start + index))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .h(px(35.0))
                            .child(
                                div()
                                    .id(("check-box", start + index))
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(if checked { FRESH_HEX } else { 0x726065 }))
                                    .bg(rgb(if checked { FRESH_HEX } else { SOLID_HEX }))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(0x523037)))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        if eligible {
                                            this.selection.toggle(&path);
                                            this.armed = false;
                                            cx.notify();
                                        }
                                    }))
                                    .child(if checked { "✓" } else { "" }),
                            )
                            .child(
                                div()
                                    .id(("check-entry", start + index))
                                    .flex_1()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(LIFTED_HEX)))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        if let Some(disk) = this.disk.clone()
                                            && let Some(item) = disk
                                                .items
                                                .iter()
                                                .find(|item| item.path == inspect_path)
                                        {
                                            this.inspect = Some(inspect_item(
                                                item,
                                                &disk.root.path,
                                                now_secs(),
                                            ));
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(bone(0.64))
                                                    .child(format!(
                                                        "{}  ·  {}",
                                                        kind_label,
                                                        age_text(
                                                            now.saturating_sub(*newest) / 86_400
                                                        )
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(bone(0.72))
                                            .child(size_text(*bytes)),
                                    ),
                            )
                            .into_any_element()
                    },
                )
                .collect();
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .h(px(28.0))
                        .children(if self.selection.is_empty() {
                            vec![
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(bone(0.8))
                                    .child("Check folders for bulk cleanup")
                                    .into_any_element(),
                            ]
                        } else {
                            vec![
                                div()
                                    .flex_1()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!(
                                        "{} selected · {}",
                                        count_text(self.selection.len() as u64),
                                        size_text(selected_bytes)
                                    ))
                                    .into_any_element(),
                                button("bulk-clear", "Clear".to_string(), false)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.selection.clear();
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                                button("bulk-review", "Review".to_string(), true)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if !this.selection.is_empty() {
                                            this.view = View::Review;
                                            this.armed = false;
                                            cx.notify();
                                        }
                                    }))
                                    .into_any_element(),
                            ]
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .h(px(32.0))
                        .child(
                            button("cleanup-sort", format!("{} ↓", self.sort.label()), false)
                                .w(px(102.0))
                                .flex()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.sort = this.sort.toggle();
                                    this.page = 0;
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .children((!matched_rows.is_empty()).then(|| {
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(bone(0.65))
                                .child(format!(
                                    "{}–{} of {}",
                                    start + 1,
                                    end,
                                    count_text(matched_rows.len() as u64)
                                ))
                        }))
                        .children((page > 0).then(|| {
                            button("check-prev", "‹".to_string(), false).on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.page = this.page.saturating_sub(1);
                                    cx.notify();
                                },
                            ))
                        }))
                        .children((page + 1 < pages).then(|| {
                            button("check-next", "›".to_string(), false).on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.page += 1;
                                    cx.notify();
                                },
                            ))
                        })),
                )
                .children(if rows.is_empty() {
                    vec![
                        div()
                            .py_2()
                            .text_size(px(12.0))
                            .text_color(bone(0.62))
                            .child(if self.filter.trees {
                                "No linked worktrees here"
                            } else {
                                "No matching folders here."
                            })
                            .into_any_element(),
                    ]
                } else {
                    rows
                })
                .into_any_element()
        };

        // Category rows: red-gradient bar = share of the largest.
        let mut kinds: Vec<(Kind, u64, u64)> = KINDS
            .iter()
            .map(|kind| (*kind, sums[kind.index()].0, sums[kind.index()].1))
            .filter(|(kind, bytes, _)| *bytes > 0 || self.filter.kind_selected(*kind))
            .collect();
        kinds.sort_by_key(|(_, bytes, _)| std::cmp::Reverse(*bytes));
        let most = kinds
            .first()
            .map(|(_, bytes, _)| *bytes)
            .unwrap_or(1)
            .max(1);
        let inner_w = SIDEBAR_W - 44.0; // 296: pad 22 each side
        let category_rows: Vec<AnyElement> = kinds
            .iter()
            .map(|(kind, bytes, count)| {
                let kind = *kind;
                let selected = self.filter.kind_selected(kind);
                let dim = if self.filter.categories != 0 && !selected {
                    0.65
                } else {
                    1.0
                };
                let bar_w = if *bytes == 0 {
                    0.0
                } else {
                    (inner_w * (*bytes as f32 / most as f32)).max(3.0)
                };
                div()
                    .id(("category", kind.index()))
                    .relative()
                    .h(px(29.0))
                    .rounded(px(7.0))
                    .bg(rgb(SOLID_HEX))
                    .border_1()
                    .border_color(bone(if selected { 0.8 } else { 0.0 }))
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(LIFTED_HEX)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.filter.toggle_kind(kind);
                        this.filter_changed();
                        cx.notify();
                    }))
                    .child(
                        // Liquid bar: depth gradient, bright skin
                        // strip on the surface, lit leading edge.
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .h(px(29.0))
                            .w(px(bar_w))
                            .bg(gradient_h(
                                with_alpha(rgb(CATEGORY_FROM_HEX).into(), dim),
                                with_alpha(rgb(CATEGORY_TO_HEX).into(), dim),
                            ))
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .h(px(3.0))
                                    .w(px(bar_w))
                                    .bg(gradient_h(
                                        with_alpha(rgb(0xff8a7a).into(), 0.10 * dim),
                                        with_alpha(rgb(0xff8a7a).into(), 0.42 * dim),
                                    )),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .h(px(29.0))
                                    .w(px(2.0))
                                    .bg(with_alpha(rgb(0xff4654).into(), 0.85 * dim)),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .px(px(10.0))
                            .h(px(29.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(bone(0.96 * dim))
                                    .child(if selected {
                                        format!("✓  {}", kind.label())
                                    } else {
                                        kind.label().to_string()
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(bone(0.70 * dim))
                                    .child(count_text(*count)),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(bone(0.96 * dim))
                                    .child(size_text(*bytes)),
                            ),
                    )
                    .into_any_element()
            })
            .collect();
        let kind_room = (((height - 600.0) / 33.0) as usize).clamp(1, 8);
        let categories_overflow = kinds.len() > kind_room;

        let share = if scope_bytes > 0 {
            matched_bytes as f64 / scope_bytes as f64
        } else {
            0.0
        };
        let tube_total = root_bytes.max(1) as f32;
        let keep_w = inner_w
            * (root_bytes.saturating_sub(matched_bytes.min(root_bytes)) as f32 / tube_total);
        let red_w = inner_w * (matched_bytes.min(root_bytes) as f32 / tube_total);
        let lead = if self.scanning {
            format!(
                "Reading {} files",
                count_text(disk.as_ref().map(|disk| disk.files).unwrap_or(0))
            )
        } else if self.filter.trees {
            format!(
                "{} {} to review",
                count_text(matched_count as u64),
                if matched_count == 1 {
                    "worktree"
                } else {
                    "worktrees"
                }
            )
        } else {
            format!(
                "{} {} to review",
                count_text(matched_count as u64),
                if matched_count == 1 {
                    "folder"
                } else {
                    "folders"
                }
            )
        };
        let tube_caption = if self.space.total > 0 {
            self.space.gauge_text()
        } else {
            format!("{} in {}", size_text(root_bytes), root_name)
        };
        let denied = disk.as_ref().map(|disk| disk.denied).unwrap_or(0);

        let panel: AnyElement = if reviewing {
            let items: Vec<(String, String, u64)> = disk
                .as_ref()
                .map(|disk| {
                    self.selection
                        .selected_items(&disk.items)
                        .iter()
                        .map(|item| {
                            (
                                item_title(item, &disk.root.path),
                                item.path.to_string_lossy().into_owned(),
                                item.bytes,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let count = items.len();
            let rows: Vec<AnyElement> = items
                .into_iter()
                .map(|(title, path, bytes)| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pb_3()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(bone(0.82))
                                        .child(size_text(bytes)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(bone(0.70))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis_start()
                                .child(path),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .w(px(SIDEBAR_W))
                .flex()
                .flex_col()
                .gap_2()
                .px(px(22.0))
                .py(px(18.0))
                .child(
                    div()
                        .text_size(px(21.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Review cleanup"),
                )
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.84))
                        .child(format!(
                            "{} {}  ·  {}",
                            count_text(count as u64),
                            if count == 1 { "item" } else { "items" },
                            size_text(selected_bytes)
                        )),
                )
                .child(
                    div()
                        .id("review-scroll")
                        .flex_1()
                        .overflow_y_scroll()
                        .children(rows),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.8))
                        .child(if self.armed {
                            "Press Confirm to move these folders to the Trash. \
                             Nothing is emptied; you can restore them from Trash."
                        } else {
                            "Check all paths. Folders include all contents."
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            button("review-back", "Back".to_string(), false)
                                .w(px(70.0))
                                .h(px(34.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.view = View::Map;
                                    this.armed = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("review-trash")
                                .flex_1()
                                .h(px(34.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_lg()
                                .bg(rgb(if self.armed { BONE_HEX } else { FRESH_HEX }))
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(if self.armed { 0x4a0410 } else { BONE_HEX }))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0xec2a40)))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    if this.armed {
                                        this.move_to_trash(cx);
                                    } else if !this.selection.is_empty() && !this.busy {
                                        this.armed = true;
                                        cx.notify();
                                    }
                                }))
                                .child(if self.busy {
                                    "Moving…".to_string()
                                } else if self.armed {
                                    format!(
                                        "Confirm move {} · {}",
                                        count_text(count as u64),
                                        size_text(selected_bytes)
                                    )
                                } else {
                                    format!(
                                        "Move {} {} to Trash",
                                        count_text(count as u64),
                                        if count == 1 { "item" } else { "items" }
                                    )
                                }),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .w(px(SIDEBAR_W))
                .flex()
                .flex_col()
                .px(px(22.0))
                .py(px(18.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(bone(0.72))
                                        .child(lead),
                                )
                                .child(
                                    div()
                                        .font_family(SERIF_FAMILY)
                                        .text_size(px(if matched_bytes >= 100_000_000_000 {
                                            36.0
                                        } else {
                                            41.0
                                        }))
                                        .child(size_text(matched_bytes)),
                                )
                                .children(cfg!(windows).then(|| {
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(bone(0.72))
                                        .child("Logical size · not space freed")
                                })),
                        )
                        .child(
                            div().w(px(88.0)).h(px(101.0)).child(
                                canvas(
                                    |_bounds, _window, _cx| {},
                                    move |bounds, _state, window, _cx| {
                                        paint_drop_logo(bounds, Some(share), window);
                                    },
                                )
                                .size_full(),
                            ),
                        ),
                )
                .child(
                    div()
                        .mt(px(8.0))
                        .h(px(12.0))
                        .flex()
                        .flex_row()
                        .rounded(px(6.0))
                        .bg(rgb(SOLID_HEX))
                        .border_1()
                        .border_color(rgb(TUBE_BORDER_HEX))
                        .overflow_hidden()
                        .child(div().w(px(keep_w)).h(px(12.0)).bg(rgb(TUBE_KEEP_HEX)))
                        .child(div().w(px(red_w)).h(px(12.0)).bg(rgb(TUBE_RED_HEX))),
                )
                .child(
                    div()
                        .mt(px(7.0))
                        .text_size(px(12.5))
                        .text_color(bone(0.62))
                        .truncate()
                        .child(tube_caption),
                )
                .children((denied > 0).then(|| {
                    div()
                        .text_size(px(12.0))
                        .text_color(bone(0.62))
                        .child(format!(
                            "Could not read all entries in {} folders.",
                            count_text(denied)
                        ))
                }))
                .child(
                    div()
                        .mt(px(14.0))
                        .flex()
                        .flex_row()
                        .gap(px(5.0))
                        .child(
                            button("source-cleanup", "Cleanup".to_string(), !self.filter.trees)
                                .w(px((inner_w - 5.0) * 0.5))
                                .h(px(28.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    if this.filter.trees {
                                        this.filter.trees = false;
                                        this.filter_changed();
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            button(
                                "source-trees",
                                format!(
                                    "Worktrees  {}",
                                    count_text(
                                        disk.as_ref()
                                            .map(|disk| disk.linked_worktrees)
                                            .unwrap_or(0)
                                    )
                                ),
                                self.filter.trees,
                            )
                            .w(px((inner_w - 5.0) * 0.5))
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    if !this.filter.trees {
                                        this.filter.trees = true;
                                        this.filter_changed();
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .mt(px(10.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(bone(0.82))
                        .child("Minimum size"),
                )
                .child(segmented(
                    cx,
                    "size",
                    &SIZE_LABELS,
                    self.filter.size_idx,
                    true,
                ))
                .child(
                    div()
                        .mt(px(10.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(bone(0.82))
                        .child("Unchanged for at least"),
                )
                .child(segmented(
                    cx,
                    "age",
                    &AGE_LABELS,
                    self.filter.age_idx,
                    false,
                ))
                .children((!self.filter.trees).then(|| {
                    div()
                        .mt(px(10.0))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .h(px(22.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(bone(0.84))
                                        .child("Categories"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(bone(0.6))
                                        .child(if self.filter.categories == 0 {
                                            "Select one or more".to_string()
                                        } else {
                                            format!(
                                                "{} selected",
                                                self.filter.categories.count_ones()
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .id("categories-scroll")
                                .flex()
                                .flex_col()
                                .gap_1()
                                .when(categories_overflow, |style| {
                                    style.h(px(kind_room as f32 * 33.0)).overflow_y_scroll()
                                })
                                .children(if category_rows.is_empty() {
                                    vec![
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(bone(0.62))
                                            .child("No matching folders here.")
                                            .into_any_element(),
                                    ]
                                } else {
                                    category_rows
                                }),
                        )
                        .children(categories_overflow.then(|| {
                            div()
                                .text_size(px(11.0))
                                .text_color(bone(0.64))
                                .child(format!("Scroll for all {} categories", kinds.len()))
                        }))
                        .into_any_element()
                }))
                .child(div().flex_1())
                .child(bottom)
                .into_any_element()
        };

        // Full cleanup list (the sidebar checklist's big sibling).
        let cleanup_list: AnyElement = {
            let pages = page_count(matched_rows.len(), PAGE_SIZE).max(1);
            let page = self.page.min(pages - 1);
            let start = page * PAGE_SIZE;
            let end = (start + PAGE_SIZE).min(matched_rows.len());
            let rows: Vec<AnyElement> = matched_rows[start..end]
                .iter()
                .enumerate()
                .map(
                    |(index, (path, title, kind_label, bytes, newest, eligible))| {
                        let path = path.clone();
                        let path_display = path.to_string_lossy().into_owned();
                        let checked = self.selection.contains(&path);
                        let eligible = *eligible;
                        div()
                            .id(("cleanup-row", start + index))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px_4()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(LIFTED_HEX)))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                if eligible {
                                    this.selection.toggle(&path);
                                    this.armed = false;
                                    cx.notify();
                                }
                            }))
                            .child(
                                div()
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(if checked { FRESH_HEX } else { 0x726065 }))
                                    .bg(rgb(if checked { FRESH_HEX } else { SOLID_HEX }))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(if !eligible {
                                        "—"
                                    } else if checked {
                                        "✓"
                                    } else {
                                        ""
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .child(div().truncate().child(title.clone()))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(bone(0.55))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis_start()
                                            .child(path_display),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(0xff8a7a))
                                    .child(kind_label.clone()),
                            )
                            .child(div().child(size_text(*bytes)))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(bone(0.62))
                                    .child(age_text(now.saturating_sub(*newest) / 86_400)),
                            )
                            .into_any_element()
                    },
                )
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
                        .py_2()
                        .child(
                            div()
                                .text_size(px(18.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if self.filter.trees {
                                    "Git worktrees"
                                } else {
                                    "Cleanup"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(bone(0.62))
                                .child(format!(
                                    "{} selected · {}",
                                    count_text(self.selection.len() as u64),
                                    size_text(selected_bytes)
                                )),
                        )
                        .child(div().flex_1())
                        .child(
                            button(
                                "cleanup-list-sort",
                                format!("{} ↓", self.sort.label()),
                                false,
                            )
                            .on_click(cx.listener(
                                |this, _event, _window, cx| {
                                    this.sort = this.sort.toggle();
                                    this.page = 0;
                                    cx.notify();
                                },
                            )),
                        )
                        .children((page > 0).then(|| {
                            button("cleanup-prev", "‹ Prev".to_string(), false).on_click(
                                cx.listener(|this, _event, _window, cx| {
                                    this.page = this.page.saturating_sub(1);
                                    cx.notify();
                                }),
                            )
                        }))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(bone(0.62))
                                .child(format!("Page {} of {}", page + 1, pages)),
                        )
                        .children((page + 1 < pages).then(|| {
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
                                    cx.notify();
                                }),
                            )
                        }))
                        .child(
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
                            )),
                        ),
                )
                .child(
                    div()
                        .id("cleanup-scroll")
                        .flex_1()
                        .overflow_y_scroll()
                        .children(if rows.is_empty() {
                            vec![
                                div()
                                    .py_3()
                                    .text_color(bone(0.55))
                                    .child(if self.filter.trees {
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
        };

        let left_column = div()
            .flex_1()
            .flex()
            .flex_col()
            .pl_4()
            .child(header)
            .child(toolbar)
            .children(volumes_row)
            .child(if in_cleanup {
                cleanup_list
            } else {
                map_element.into_any_element()
            })
            .child(footer);

        div()
            .relative()
            .size_full()
            .flex()
            .flex_row()
            // Root font carries the Bengali fallback so folder
            // names in Bengali shape instead of .notdef; serif
            // overrides keep the fallback chain.
            .font(Font {
                family: SANS_FAMILY.into(),
                features: FontFeatures::default(),
                fallbacks: Some(FontFallbacks::from_fonts(vec![
                    crate::fonts::BENGALI_FAMILY.to_string(),
                ])),
                weight: FontWeight::default(),
                style: FontStyle::default(),
            })
            .bg(rgb(BG_HEX))
            .text_color(rgb(BONE_HEX))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key))
            .child(left_column)
            .children((!in_cleanup).then_some(panel))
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
                    .rounded_lg()
                    .bg(rgb(SOLID_HEX))
                    .border_1()
                    .border_color(rgb(TUBE_BORDER_HEX))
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
            .children(update_overlay)
    }
}

/// Segmented range pills (Minimum size / Unchanged for at least):
/// solid track, selected pill `0x513339`, click sets the step.
fn segmented(
    cx: &mut Context<LeechView>,
    id: &'static str,
    labels: &[&str; 5],
    selected: usize,
    is_size: bool,
) -> Div {
    let cells: Vec<AnyElement> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let active = index == selected;
            // Upstream widths: (296-6)/5 each, size "100 MB"
            // +12 and the rest -3 so the label fits.
            let cell_w = (296.0 - 6.0) / 5.0
                + if !is_size {
                    0.0
                } else if index == 2 {
                    12.0
                } else {
                    -3.0
                };
            div()
                .id((id, index))
                .w(px(cell_w))
                .h(px(25.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgb(if active { PILL_ON_HEX } else { SOLID_HEX }))
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(bone(if active { 1.0 } else { 0.75 }))
                .cursor_pointer()
                .hover(move |style| {
                    style.bg(rgb(if active {
                        PILL_ON_HOVER_HEX
                    } else {
                        LIFTED_HEX
                    }))
                })
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    if is_size {
                        this.filter.size_idx = index;
                    } else {
                        this.filter.age_idx = index;
                    }
                    this.filter_changed();
                    cx.notify();
                }))
                .child(label.to_string())
                .into_any_element()
        })
        .collect();
    div()
        .mt(px(5.0))
        .flex()
        .flex_row()
        .p(px(3.0))
        .rounded(px(9.0))
        .bg(rgb(SOLID_HEX))
        .children(cells)
}

/// Every loose file under `node`, for the 3D largest-files list.
fn collect_files_ui(node: &Node, out: &mut Vec<(String, PathBuf, u64, u64)>) {
    for file in &node.loose {
        if file.bytes > 0 {
            out.push((
                file.name.clone(),
                file.path.clone(),
                file.bytes,
                file.modified,
            ));
        }
    }
    for child in &node.children {
        collect_files_ui(child, out);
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

/// Horizontal gradient, left colour first (category bars).
fn gradient_h(left: Hsla, right: Hsla) -> Background {
    linear_gradient(
        90.0,
        linear_color_stop(left, 0.0),
        linear_color_stop(right, 1.0),
    )
}

fn bounds_of(origin: Point<Pixels>, rect: Rect, inset: f64) -> Bounds<Pixels> {
    Bounds {
        origin: origin + point(px((rect.x + inset) as f32), px((rect.y + inset) as f32)),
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
    paint_text_styled(window, cx, position, text, font_px, color, false, false);
}

/// Canvas text in the bundled faces; `serif` swaps to Source
/// Serif 4 Display, `semibold` the Inter weight.
#[allow(clippy::too_many_arguments)]
fn paint_text_styled(
    window: &mut Window,
    cx: &mut App,
    position: Point<Pixels>,
    text: &str,
    font_px: f32,
    color: Hsla,
    serif: bool,
    semibold: bool,
) {
    paint_text_weighted(
        window,
        cx,
        position,
        text,
        font_px,
        color,
        serif,
        if semibold {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::default()
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_text_weighted(
    window: &mut Window,
    cx: &mut App,
    position: Point<Pixels>,
    text: &str,
    font_px: f32,
    color: Hsla,
    serif: bool,
    weight: FontWeight,
) {
    if text.is_empty() {
        return;
    }
    let shared: SharedString = text.to_string().into();
    let mut font = window.text_style().font();
    font.family = if serif { SERIF_FAMILY } else { SANS_FAMILY }.into();
    if font.fallbacks.is_none() {
        font.fallbacks = Some(FontFallbacks::from_fonts(vec![
            crate::fonts::BENGALI_FAMILY.to_string(),
        ]));
    }
    font.weight = weight;
    let run = TextRun {
        len: shared.len(),
        font,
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

fn paint_polyline(
    window: &mut Window,
    origin: Point<Pixels>,
    points: &[MatPoint],
    width: f32,
    color: Hsla,
    close: bool,
) {
    if points.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(origin + point(px(points[0].x as f32), px(points[0].y as f32)));
    for vertex in &points[1..] {
        builder.line_to(origin + point(px(vertex.x as f32), px(vertex.y as f32)));
    }
    if close {
        builder.close();
    }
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

/// Blood drop in `bounds`: the logo (level `None`, full red
/// gradient + highlight) or the sidebar gauge (liquid fills
/// `level` under a wavy surface, dark glass above, rim stroke).
fn paint_drop_logo(bounds: Bounds<Pixels>, level: Option<f64>, window: &mut Window) {
    let origin = bounds.origin;
    let width = f32::from(bounds.size.width) as f64;
    let height = f32::from(bounds.size.height) as f64;
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let outline = drop_outline(width, height);
    let fill_level = level.unwrap_or(1.0).clamp(0.0, 1.0);
    if level.is_some() {
        // Dark glass body, then the liquid below the surface.
        paint_polygon(
            window,
            origin,
            &outline,
            gradient(rgb(0x2a0d12).into(), rgb(0x170609).into()),
        );
        let surface_y = height * (1.0 - fill_level);
        let steps = 24usize;
        let mut liquid: Vec<MatPoint> = (0..=steps)
            .map(|step| {
                let x = width * step as f64 / steps as f64;
                let wave = (x * 0.11).sin() * 2.2 + (x * 0.23).cos() * 1.2;
                MatPoint::new(x, clamp_range(surface_y + wave, 0.0, height))
            })
            .collect();
        // Clip the liquid polygon to the drop by walking the
        // outline below the surface between the surface ends.
        let below: Vec<MatPoint> = outline
            .iter()
            .filter(|point| point.y >= surface_y)
            .copied()
            .collect();
        if fill_level > 0.001 && !below.is_empty() {
            liquid.extend(below);
            paint_polygon(
                window,
                origin,
                &liquid,
                gradient(rgb(0xe01731).into(), rgb(0x5a0412).into()),
            );
        }
    } else {
        paint_polygon(
            window,
            origin,
            &outline,
            gradient(rgb(0xe01731).into(), rgb(0x5a0412).into()),
        );
    }
    paint_polyline(
        window,
        origin,
        &outline,
        1.2,
        with_alpha(rgb(0xff7a6a).into(), 0.45),
        true,
    );
    // Marble veins inside the drop (no specular disc: it read
    // as a grey blob at logo size).
    for (seed, alpha) in [(7u64, 0.20f32), (19, 0.13)] {
        let line = vein_polyline(seed, width * 0.72, height * 0.62, 0);
        let points: Vec<MatPoint> = line
            .into_iter()
            .map(|point| MatPoint::new(width * 0.14 + point.x, height * 0.30 + point.y))
            .collect();
        paint_polyline(
            window,
            origin,
            &points,
            (width * 0.02).clamp(0.7, 1.8) as f32,
            with_alpha(rgb(0xffc9c4).into(), alpha),
            false,
        );
    }
}

/// Marble vein strokes across a tile: seeded wandering polylines
/// in translucent bone, denser/brighter on wet red marble. This
/// is the stroke approximation of the shader's caustic web; the
/// CPU shot samples the same field per pixel (`marble_vein`).
fn paint_veins(
    window: &mut Window,
    origin: Point<Pixels>,
    rect: Rect,
    seed: u64,
    strength: f32,
    alpha: f32,
    lit: bool,
) {
    // Hover vein lighting: brighter, wider veins on the tile
    // under the pointer (approximation of the shader light).
    let strength = if lit { strength * 1.9 } else { strength };
    if rect.w < 36.0 || rect.h < 28.0 {
        return;
    }
    let area = rect.w * rect.h;
    let count = ((area / 9000.0) as usize).clamp(3, 11);
    for index in 0..count {
        let line = vein_polyline(seed, rect.w, rect.h, index);
        let points: Vec<MatPoint> = line
            .into_iter()
            .map(|point| MatPoint::new(rect.x + point.x, rect.y + point.y))
            .collect();
        // Sample the field at the midpoint so some veins glow
        // and others stay faint, like contour crests vs pools.
        let mid = points[points.len() / 2];
        let crest = marble_vein(
            seed,
            (mid.x - rect.x) as f32,
            (mid.y - rect.y) as f32,
            (rect.w.min(rect.h) as f32 * 0.55).clamp(36.0, 110.0),
        );
        let width = 0.8 + crest * 1.6 + if lit { 0.8 } else { 0.0 };
        paint_polyline(
            window,
            origin,
            &points,
            width,
            with_alpha(
                rgb(BONE_HEX).into(),
                alpha * strength * (0.25 + 0.75 * crest),
            ),
            false,
        );
    }
}

fn paint_label(tile: &Tile, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    // Hero label on a large cleanup tile (upstream label()).
    if tile.is_item && tile.rect.w > 174.0 && tile.rect.h > 111.0 {
        let big = tile.rect.w > 260.0 && tile.rect.h > 150.0;
        let number = if big { 36.0 } else { 24.0 };
        let base = tile.rect.y + tile.rect.h - if big { 100.0 } else { 85.0 };
        let max_chars = (tile.rect.w / 8.5) as usize;
        paint_text_styled(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 14.0), px(base as f32)),
            &truncate_to(&tile.hero_title, max_chars),
            14.0,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha),
            false,
            true,
        );
        paint_text(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 14.0), px(base as f32 + 20.0)),
            &truncate_to(&tile.hero_detail, max_chars),
            12.0,
            with_alpha(rgb(BONE_HEX).into(), 0.80 * tile.alpha),
        );
        paint_text_styled(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 14.0), px(base as f32 + 39.0)),
            &size_text(tile.bytes),
            number,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha),
            true,
            false,
        );
        return;
    }
    if tile.rect.w > 46.0 && tile.rect.h > 22.0 {
        // Leaf labels are medium (group heads semibold), sized
        // 12.5 outer / 13 large inner / 11 small (upstream).
        let size = if tile.depth == 0 {
            12.5
        } else if tile.rect.w > 140.0 && tile.rect.h > 80.0 {
            13.0
        } else {
            11.0
        };
        let max_chars = (tile.rect.w / 7.0) as usize;
        paint_text_weighted(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 7.0), px(tile.rect.y as f32 + 5.0)),
            &truncate_to(&tile.label, max_chars),
            size,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha),
            false,
            FontWeight::MEDIUM,
        );
        if tile.rect.h > 40.0 {
            paint_text(
                window,
                cx,
                origin
                    + point(
                        px(tile.rect.x as f32 + 7.0),
                        px(tile.rect.y as f32 + 5.0 + size * 1.35),
                    ),
                &size_text(tile.bytes),
                11.0,
                with_alpha(rgb(BONE_HEX).into(), 0.91 * tile.alpha),
            );
        }
    }
}

/// A folder frame: near-black body, faint rim, head band with
/// the name left and size right. Children paint over afterwards.
fn paint_frame(tile: &Tile, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let body = bounds_of(origin, tile.rect, 0.5);
    if body.size.width <= px(0.0) || body.size.height <= px(0.0) {
        return;
    }
    window.paint_quad(
        fill(
            body,
            gradient(
                with_alpha(rgb(0x171114).into(), tile.alpha),
                with_alpha(rgb(0x0d090a).into(), tile.alpha),
            ),
        )
        .corner_radii(px(11.0)),
    );
    paint_polyline(
        window,
        origin,
        &rect_corners(tile.rect),
        1.0,
        with_alpha(rgb(BONE_HEX).into(), 0.14 * tile.alpha),
        true,
    );
    if tile.head_height > 0.0 {
        let (font_px, alpha) = if tile.depth == 0 {
            (12.5, 0.92)
        } else {
            (11.0, 0.62)
        };
        let size_label = size_text(tile.bytes);
        let size_width = size_label.len() as f32 * 6.2;
        paint_text_styled(
            window,
            cx,
            origin
                + point(
                    px(tile.rect.x as f32 + 9.0),
                    px(tile.rect.y as f32 + (tile.head_height as f32 - font_px) * 0.5),
                ),
            &truncate_to(
                &tile.label,
                ((tile.rect.w - size_width as f64 - 26.0) / 7.0).max(1.0) as usize,
            ),
            font_px,
            with_alpha(rgb(BONE_HEX).into(), alpha * tile.alpha),
            false,
            true,
        );
        paint_text(
            window,
            cx,
            origin
                + point(
                    px(tile.rect.x as f32 + tile.rect.w as f32 - 8.0 - size_width),
                    px(tile.rect.y as f32 + (tile.head_height as f32 - 11.0) * 0.5),
                ),
            &size_label,
            11.0,
            with_alpha(rgb(BONE_HEX).into(), alpha * 0.62 * tile.alpha),
        );
    }
}

/// A liquid marble vessel: tinted glass, marble veins, wavy
/// surface with skin strip, depth-graded red body, top light
/// band, inner glow rim. Dry tiles are muted marble by tint.
fn paint_vessel(tile: &Tile, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let body = bounds_of(origin, tile.rect, 0.5);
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
        .corner_radii(px(9.0)),
    );
    let rect = Rect::new(
        tile.rect.x + 1.0,
        tile.rect.y + 1.0,
        (tile.rect.w - 2.0).max(0.0),
        (tile.rect.h - 2.0).max(0.0),
    );
    let seed = seed_of(
        tile.path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| tile.label.clone())
            .as_str(),
    );
    let vessel = Vessel::with_level(rect.w, rect.h, tile.level);
    // Tiny tiles (inner size under 4pt) paint dry: a liquid
    // surface band has no room and its clamp bounds invert —
    // the v0.3.0 startup crash on a 3.91pt-high tile.
    if tile.level > 0.001 && vessel.depth > 0.5 && rect.w >= 4.0 && rect.h >= 4.0 {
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
                    clamp_range(
                        rect.y + vessel.surface_y + wave,
                        rect.y + 1.0,
                        rect.y + rect.h - 1.0,
                    ),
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
        // Marble veins over the liquid, brighter than dry glass.
        paint_veins(window, origin, rect, seed, 0.55, tile.alpha, tile.lit);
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
        // Top light band and inner glow rim.
        let band = Rect::new(rect.x, rect.y, rect.w, 7.0_f64.min(rect.h));
        window.paint_quad(
            fill(
                bounds_of(origin, band, 0.0),
                gradient(
                    with_alpha(rgb(0xff8a7a).into(), 0.30 * tile.alpha),
                    with_alpha(rgb(0xff8a7a).into(), 0.0),
                ),
            )
            .corner_radii(px(9.0)),
        );
        paint_polyline(
            window,
            origin,
            &rect_corners(rect),
            2.0,
            with_alpha(
                rgb(FRESH_HEX).into(),
                if tile.lit { 0.95 } else { 0.55 } * tile.alpha,
            ),
            true,
        );
    } else {
        paint_veins(window, origin, rect, seed, 0.34, tile.alpha, tile.lit);
        paint_polyline(
            window,
            origin,
            &rect_corners(rect),
            if tile.lit { 1.6 } else { 1.0 },
            with_alpha(
                rgb(BONE_HEX).into(),
                if tile.lit { 0.45 } else { 0.16 } * tile.alpha,
            ),
            true,
        );
    }
    paint_label(tile, origin, window, cx);
}

/// The 3D cutaway: three isometric slabs (detail frames per
/// layer), red branch region, dark grey rest, vein tube between
/// layer anchors with glow, LEVEL gutter labels, dark chips.
fn paint_tiles_3d(
    tiles: &[Tile],
    roots: &[(String, u64)],
    clock: f64,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let origin: Point<Pixels> = bounds.origin;
    let map = Rect::new(
        0.0,
        0.0,
        f32::from(bounds.size.width) as f64,
        f32::from(bounds.size.height) as f64,
    );
    let layers = tiles.iter().map(|tile| tile.layer + 1).max().unwrap_or(0);
    // Anchor per layer: centre of its branch tile (the folder
    // the next layer descends into).
    let mut anchors: Vec<MatPoint> = Vec::new();
    for layer in 0..layers {
        for tile in tiles.iter().filter(|tile| tile.layer == layer) {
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
        for tile in tiles.iter().filter(|tile| tile.layer == layer) {
            let Some(faces) = tile.faces else {
                continue;
            };
            let color = hsla_of(
                Rgba::from_hex(tile.hex).scaled(face_shade(FaceKind::Roof)),
                tile.alpha,
            );
            paint_polygon(window, origin, &faces.roof, color.into());
            // Marble veins sheared onto the roof: vein walks in
            // tile space, bilinearly mapped to the roof quad.
            if tile.rect.w > 60.0 && tile.rect.h > 36.0 {
                let seed = seed_of(
                    tile.path()
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_else(|| tile.label.clone())
                        .as_str(),
                );
                let wet = tile.level > 0.001 || tile.is_item;
                for index in 0..4 {
                    let line = vein_polyline(seed, tile.rect.w, tile.rect.h, index);
                    let points: Vec<MatPoint> = line
                        .into_iter()
                        .map(|point| {
                            let u = point.x / tile.rect.w.max(1.0);
                            let v = point.y / tile.rect.h.max(1.0);
                            let top = MatPoint::new(
                                faces.roof[0].x + (faces.roof[1].x - faces.roof[0].x) * u,
                                faces.roof[0].y + (faces.roof[1].y - faces.roof[0].y) * u,
                            );
                            let bottom = MatPoint::new(
                                faces.roof[3].x + (faces.roof[2].x - faces.roof[3].x) * u,
                                faces.roof[3].y + (faces.roof[2].y - faces.roof[3].y) * u,
                            );
                            MatPoint::new(
                                top.x + (bottom.x - top.x) * v,
                                top.y + (bottom.y - top.y) * v,
                            )
                        })
                        .collect();
                    paint_polyline(
                        window,
                        origin,
                        &points,
                        1.1,
                        with_alpha(
                            rgb(if wet { 0xff8a7a } else { BONE_HEX }).into(),
                            tile.alpha
                                * if tile.lit {
                                    0.75
                                } else if wet {
                                    0.40
                                } else {
                                    0.16
                                },
                        ),
                        false,
                    );
                }
            }
            paint_polyline(
                window,
                origin,
                &faces.roof,
                1.0,
                with_alpha(rgb(BONE_HEX).into(), 0.18 * tile.alpha),
                true,
            );
            if tile.selected {
                paint_polyline(
                    window,
                    origin,
                    &faces.roof,
                    2.25,
                    with_alpha(rgb(BONE_HEX).into(), tile.alpha),
                    true,
                );
            }
        }
        // LEVEL label in the left gutter + anchor for the tube.
        let target = layer_target(map, layer, layers.max(1));
        let label_y = target.y + target.h / 2.0 - 30.0;
        if let Some((root_name, root_bytes)) = roots.get(layer) {
            paint_text_styled(
                window,
                cx,
                origin + point(px(4.0), px(label_y as f32)),
                &format!("LEVEL 0{}", layer + 1),
                10.5,
                with_alpha(rgb(0xff7782).into(), 1.0),
                false,
                true,
            );
            paint_text_styled(
                window,
                cx,
                origin + point(px(4.0), px(label_y as f32 + 18.0)),
                &truncate_to(root_name, 14),
                14.0,
                rgb(BONE_HEX).into(),
                false,
                true,
            );
            paint_text(
                window,
                cx,
                origin + point(px(4.0), px(label_y as f32 + 39.0)),
                &size_text(*root_bytes),
                12.0,
                rgb(0xcaa7ac).into(),
            );
        }
        if let Some(anchor_tile) = tiles
            .iter()
            .find(|tile| tile.layer == layer && tile.branch)
            .or_else(|| {
                tiles
                    .iter()
                    .filter(|tile| tile.layer == layer && tile.depth == 0)
                    .max_by_key(|tile| tile.bytes)
            })
            && let Some(faces) = anchor_tile.faces
        {
            let center = MatPoint::new(
                faces.roof.iter().map(|p| p.x).sum::<f64>() / 4.0,
                faces.roof.iter().map(|p| p.y).sum::<f64>() / 4.0,
            );
            anchors.push(center);
        }
        // Dark label chips on large depth-0 tiles.
        for tile in tiles
            .iter()
            .filter(|tile| tile.layer == layer && tile.depth == 0)
        {
            let Some(faces) = tile.faces else {
                continue;
            };
            let roof_w = faces.roof.iter().map(|p| p.x).fold(f64::MIN, f64::max)
                - faces.roof.iter().map(|p| p.x).fold(f64::MAX, f64::min);
            let roof_h = faces.roof.iter().map(|p| p.y).fold(f64::MIN, f64::max)
                - faces.roof.iter().map(|p| p.y).fold(f64::MAX, f64::min);
            if roof_w < 90.0 || roof_h < 30.0 {
                continue;
            }
            let center = MatPoint::new(
                faces.roof.iter().map(|p| p.x).sum::<f64>() / 4.0,
                faces.roof.iter().map(|p| p.y).sum::<f64>() / 4.0,
            );
            let chip_w = (roof_w - 12.0).min(155.0);
            let chip = Rect::new(center.x - chip_w / 2.0, center.y - 21.0, chip_w, 43.0);
            window.paint_quad(
                fill(
                    bounds_of(origin, chip, 0.0),
                    with_alpha(
                        rgb(if tile.branch { 0x28030b } else { BG_HEX }).into(),
                        0.91 * tile.alpha,
                    ),
                )
                .corner_radii(px(5.0)),
            );
            paint_text_styled(
                window,
                cx,
                origin + point(px(chip.x as f32 + 7.0), px(chip.y as f32 + 3.0)),
                &truncate_to(&tile.label, (chip_w / 8.5) as usize),
                14.0,
                with_alpha(rgb(BONE_HEX).into(), tile.alpha),
                false,
                true,
            );
            paint_text(
                window,
                cx,
                origin + point(px(chip.x as f32 + 7.0), px(chip.y as f32 + 23.0)),
                &size_text(tile.bytes),
                12.0,
                with_alpha(rgb(0xffc9c4).into(), tile.alpha),
            );
        }
    }
    // Stream between anchors: tapered ribbon (wide at the
    // source layer, narrow at the top), glowing core, and a
    // highlight travelling with the replay clock.
    if anchors.len() > 1 {
        let path = vein_path(&anchors);
        if path.len() > 1 {
            let ribbon = |half_start: f64, half_end: f64| -> Vec<MatPoint> {
                let mut left: Vec<MatPoint> = Vec::new();
                let mut right: Vec<MatPoint> = Vec::new();
                for (index, point) in path.iter().enumerate() {
                    let t = index as f64 / (path.len() - 1) as f64;
                    let half = half_start + (half_end - half_start) * t;
                    let next = path[(index + 1).min(path.len() - 1)];
                    let prev = path[index.saturating_sub(1)];
                    let (dx, dy) = (next.x - prev.x, next.y - prev.y);
                    let len = (dx * dx + dy * dy).sqrt().max(0.001);
                    let (nx, ny) = (-dy / len, dx / len);
                    left.push(MatPoint::new(point.x + nx * half, point.y + ny * half));
                    right.push(MatPoint::new(point.x - nx * half, point.y - ny * half));
                }
                left.extend(right.into_iter().rev());
                left
            };
            paint_polygon(
                window,
                origin,
                &ribbon(11.0, 3.5),
                with_alpha(rgb(FRESH_HEX).into(), 0.16).into(),
            );
            paint_polygon(
                window,
                origin,
                &ribbon(6.0, 2.0),
                gradient(
                    with_alpha(rgb(0xff4654).into(), 0.85),
                    with_alpha(rgb(FRESH_HEX).into(), 0.55),
                ),
            );
            paint_polyline(
                window,
                origin,
                &path,
                1.6,
                with_alpha(rgb(0xffc9c4).into(), 0.8),
                false,
            );
            // Travelling highlight: position cycles with clock.
            let phase = (clock * 0.22).rem_euclid(1.0);
            let at = phase * (path.len() - 1) as f64;
            let index = (at.floor() as usize).min(path.len() - 2);
            let frac = at - index as f64;
            let glow = MatPoint::new(
                path[index].x + (path[index + 1].x - path[index].x) * frac,
                path[index].y + (path[index + 1].y - path[index].y) * frac,
            );
            let node = Bounds {
                origin: origin + point(px(glow.x as f32 - 4.0), px(glow.y as f32 - 4.0)),
                size: size(px(8.0), px(8.0)),
            };
            window.paint_quad(
                fill(node, with_alpha(rgb(0xff8a7a).into(), 0.9)).corner_radii(px(4.0)),
            );
        }
        if let Some(top) = anchors.last() {
            let funnel = Bounds {
                origin: origin + point(px(top.x as f32 - 9.0), px(top.y as f32 - 5.0)),
                size: size(px(18.0), px(10.0)),
            };
            window.paint_quad(
                fill(funnel, with_alpha(rgb(FRESH_HEX).into(), 0.35)).corner_radii(px(5.0)),
            );
        }
    }
}
fn paint_tiles(
    tiles: &[Tile],
    roots: &[(String, u64)],
    clock: f64,
    mode: MaterialMode,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let origin: Point<Pixels> = bounds.origin;
    if mode == MaterialMode::ThreeD {
        paint_tiles_3d(tiles, roots, clock, bounds, window, cx);
        return;
    }
    // Halo pass under strongly wet tiles.
    for tile in tiles {
        if !tile.is_group && tile.level > 0.5 && tile.rect.w > 0.0 {
            let halo = Rect::new(
                tile.rect.x - 7.0,
                tile.rect.y - 7.0,
                tile.rect.w + 14.0,
                tile.rect.h + 14.0,
            );
            window.paint_quad(
                fill(
                    bounds_of(origin, halo, 0.0),
                    with_alpha(rgb(FRESH_HEX).into(), 0.16 * tile.alpha),
                )
                .corner_radii(px(14.0)),
            );
        }
    }
    for tile in tiles {
        if tile.rect.w <= 0.0 || tile.rect.h <= 0.0 {
            continue;
        }
        if tile.is_group {
            paint_frame(tile, origin, window, cx);
        } else {
            // Flat and Liquid both paint the marble vessel; the
            // upstream flat map is the liquid material.
            paint_vessel(tile, origin, window, cx);
        }
        if tile.selected {
            // Selected band inside the tile edge, 2.25pt bone
            // (upstream liquid shader band), bulk + manual alike.
            let band = Rect::new(
                tile.rect.x + 1.125,
                tile.rect.y + 1.125,
                (tile.rect.w - 2.25).max(0.0),
                (tile.rect.h - 2.25).max(0.0),
            );
            paint_polyline(
                window,
                origin,
                &rect_corners(band),
                2.25,
                with_alpha(rgb(BONE_HEX).into(), tile.alpha),
                true,
            );
        }
    }
}

/// Initial window size: 1440x900, overridable with
/// `LEECH_WINDOW_SIZE=WIDTHxHEIGHT` (CI smoke runs several sizes
/// incl. the v0.3.0 crash geometry). Parsed defensively: any
/// malformed/non-finite value falls back to the default, sizes
/// clamp into 320..=3840 x 200..=2160.
fn initial_window_size() -> (f32, f32) {
    let Ok(spec) = std::env::var("LEECH_WINDOW_SIZE") else {
        return (1440.0, 900.0);
    };
    let mut parts = spec.split(['x', 'X']);
    let parsed = (|| {
        let width: f32 = parts.next()?.trim().parse().ok()?;
        let height: f32 = parts.next()?.trim().parse().ok()?;
        if parts.next().is_some() || !width.is_finite() || !height.is_finite() {
            return None;
        }
        Some((width.clamp(320.0, 3840.0), height.clamp(200.0, 2160.0)))
    })();
    parsed.unwrap_or((1440.0, 900.0))
}

pub fn run(root_path: PathBuf) {
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            // Bundled custom fonts for all window text.
            let _ = cx.text_system().add_fonts(crate::fonts::embedded());
            let (width, height) = initial_window_size();
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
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
