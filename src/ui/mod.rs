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
    QuitMode, Render, SharedString, Stateful, TextAlign, TextRun, TitlebarOptions, Window,
    WindowBounds, WindowOptions, canvas, div, fill, linear_color_stop, linear_gradient, point,
    px, rgb, size,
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
    air_gap, face_shade, glass_stops, halo_strength, hit_test_boxes, layer_projection,
    layer_target, liquid_color,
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
/// Upstream layout constants (`app.blood`): PAD 16, TOP 100
/// (52 crumbs + 48 tools), FOOT 40, PANEL 340, macOS window
/// buttons 88.
const MAC_BUTTONS_W: f32 = 88.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Map,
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
    /// The REST "small files" cell.
    is_rest: bool,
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
    /// Inspect card: first Move to Trash press arms, second moves.
    inspect_armed: bool,
    busy: bool,
    /// Last worktree check (local + GitHub), keyed by path.
    review: Option<(PathBuf, Review)>,
    checking: bool,
    /// Ctrl/Cmd-click manual cleanup selection (personal folders).
    manual: Vec<ManualItem>,
    /// Eased sidebar total (upstream `shown`).
    shown_total: f64,
    shown_goal: f64,
    /// Seconds a drained vessel stays while liquid runs out.
    ebb: f64,
    /// Folder zoom 0..1 over 0.36s; clicks gated below 0.55.
    zoom: f64,
    zoom_inward: bool,
    /// Animated category bar shares/stir by kind index.
    bar_share: [f32; 15],
    bar_targets: [f32; 15],
    bar_stir: [f32; 15],
    /// Search editing cursor/selection (byte indices) + blink.
    search_cursor: usize,
    search_anchor: Option<usize>,
    search_blink: f64,
    /// 3D largest-files list vs folder checklist toggle, and
    /// the pinned (traced) file path.
    show_largest_files: bool,
    flow_pinned: Option<PathBuf>,
    /// Scan start, for the toolbar progress seconds.
    scan_started: Option<Instant>,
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
        .rounded(px(6.0))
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


/// Checklist rows that fit (upstream `page_size`):
/// `(h - 540) / 36` clamped to 3..=7.
fn page_size_for(height: f32) -> usize {
    (((height - 540.0) / 36.0).max(3.0) as usize).clamp(3, 7)
}

/// Category rows above the list/card (upstream `kind_room`).
fn kind_room_for(height: f32, flow_open: bool, picked: bool, page_size: usize) -> usize {
    let reserve = if picked {
        210.0
    } else {
        38.0 + page_size as f32 * 36.0
    };
    ((height - if flow_open { 465.0 } else { 431.0 } - reserve) / 33.0)
        .max(1.0) as usize
}

/// Tube segments (upstream `tube_widths`): keep + red widths.
/// On Windows a whole-volume tube shows capacity only, because
/// logical scan totals cannot share the stack.
#[allow(clippy::too_many_arguments)]
fn tube_widths(
    whole: bool,
    total: u64,
    free: u64,
    used: f64,
    shown: f64,
    reading: bool,
    windows: bool,
    width: f32,
) -> (f32, f32) {
    let volume = whole && total > 0;
    let capacity_only = volume && windows;
    let all = if volume {
        total as f64
    } else {
        used.max(1.0)
    };
    let bad = if capacity_only {
        0.0
    } else {
        shown.min(used)
    };
    let taken = if volume && (capacity_only || !reading) {
        all - free as f64
    } else {
        used
    };
    let keep = (width as f64 * ((taken - bad) / all).clamp(0.0, 1.0)) as f32;
    (keep, (width as f64 * bad / all) as f32)
}

/// Review noun (upstream `bulk_review`): manual selections count
/// items, bulk cleanup counts folders.
fn review_label(manual: bool, count: usize) -> String {
    match (manual, count) {
        (true, 1) => "1 item".to_string(),
        (true, _) => format!("{} items", count_text(count as u64)),
        (false, 1) => "1 folder".to_string(),
        (false, _) => format!("{} folders", count_text(count as u64)),
    }
}

/// Display path with the home folder folded to `~` (upstream
/// `path_text` with place `~`); other paths keep their usual form.
fn display_path(path: &Path) -> String {
    let usual = crate::platform::usual_path(path);
    if let Some(home) = crate::platform::home_dir() {
        if usual == home {
            return "~".to_string();
        }
        if let Ok(rest) = usual.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    usual.to_string_lossy().into_owned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitCut {
    Middle,
    Front,
}

/// Measured ellipsis (upstream `fit` in look.blood): shorten
/// until the bundled face measures within `width`; the end of a
/// path always stays (Middle keeps both ends, Front keeps end).
fn fit_measured(
    face: crate::fonts::Face,
    text: &str,
    size: f64,
    width: f64,
    cut: FitCut,
) -> String {
    if width <= 0.0 {
        return String::new();
    }
    let full = crate::fonts::measure(face, text, size);
    if full <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let count = chars.len();
    let mut room = count.min((count as f64 * width / full) as usize);
    while room >= 5 {
        let front = if cut == FitCut::Front {
            0
        } else {
            (room - 1) / 2
        };
        let back = room - 1 - front;
        let mut out: String = chars[..front].iter().collect();
        out.push('…');
        out.extend(&chars[count - back..]);
        let measured = crate::fonts::measure(face, &out, size);
        if measured <= width {
            return out;
        }
        room = (room - 1).min((room as f64 * width / measured) as usize);
    }
    String::new()
}

/// Plain control pill (upstream card `plain`): 13pt medium,
/// `0x332a2c` on `0x453a3c` hover, radius 8.
fn plain_button(id: impl Into<ElementId>, label: String) -> Stateful<Div> {
    div()
        .id(id)
        .rounded(px(8.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(bone(0.92))
        .bg(rgb(0x332a2c))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x453a3c)))
        .child(label)
}

/// Red action pill (upstream review/card): fresh red, brighter
/// hover; armed inverts to bone with deep text and white hover.
fn red_button(id: impl Into<ElementId>, label: String, armed: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(if armed { 0x4a0410 } else { BONE_HEX }))
        .bg(rgb(if armed { BONE_HEX } else { FRESH_HEX }))
        .cursor_pointer()
        .hover(move |style| {
            style.bg(rgb(if armed { 0xffffff } else { 0xec2a40 }))
        })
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
            hover_path: None,
            view: View::Map,
            selection: Selection::default(),
            sort: SortOrder::Largest,
            page: 0,
            show_volumes: false,
            volumes: Vec::new(),
            space,
            note: None,
            inspect_armed: false,
            busy: false,
            review: None,
            checking: false,
            manual: Vec::new(),
            shown_total: 0.0,
            shown_goal: 0.0,
            ebb: 0.0,
            zoom: 1.0,
            zoom_inward: true,
            bar_share: [0.0; 15],
            bar_targets: [0.0; 15],
            bar_stir: [0.0; 15],
            search_cursor: 0,
            search_anchor: None,
            search_blink: 0.0,
            show_largest_files: true,
            flow_pinned: None,
            scan_started: None,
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

    /// Rescan (upstream `start_scan`): focus, filters, selection,
    /// picked, reviews and bars all reset; the shown total eases
    /// back from zero. Trash completions use `scan_current`,
    /// which keeps the place (upstream `after_trash` + ebb).
    fn start_scan(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.stack.clear();
        self.filter.reset();
        self.matches_only = false;
        self.selection.clear();
        self.manual.clear();
        self.inspect = None;
        self.inspect_armed = false;
        self.note = None;
        self.review = None;
        self.page = 0;
        self.view = View::Map;
        self.hover = None;
        self.hover_path = None;
        self.menu = None;
        self.shown_total = 0.0;
        self.ebb = 0.0;
        self.zoom = 1.0;
        self.bar_share = [0.0; 15];
        self.bar_stir = [0.0; 15];
        self.flow_pinned = None;
        self.show_volumes = false;
        self.scan_current(cx);
    }

    /// Scan the current root, cancelling any scan in flight.
    /// Partial snapshots redraw the map while it runs.
    fn scan_current(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.scan_gen += 1;
        let generation = self.scan_gen;
        self.scanning = true;
        self.scan_started = Some(Instant::now());
        self.hover = None;
        self.hover_path = None;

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
        self.inspect_armed = false;
        self.review = None;
        self.stack.clear();
        self.inspect = None;
        self.manual.clear();
        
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
        self.shown_total = 0.0;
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
            let inward = stack.len() >= self.stack.len();
            self.stack = stack;
            self.inspect = None;
            self.inspect_armed = false;
            self.note = None;
            self.hover = None;
            self.hover_path = None;
            self.page = 0;
            self.zoom = 0.0;
            self.zoom_inward = inward;
            self.flow_pinned = None;
        }
    }

    /// Upstream: changing search/size/age/category turns Matches
    /// only on while a filter is active, and a new search drops the
    /// cleanup selection.
    fn filter_changed(&mut self) {
        // Upstream filter_changed + refilter: picked, hover, note
        // and the whole bulk/manual selection drop.
        self.matches_only = self.filter.active();
        self.page = 0;
        self.selection.clear();
        self.manual.clear();
        self.inspect = None;
        self.inspect_armed = false;
        self.hover = None;
        self.hover_path = None;
        self.note = None;
        self.menu = None;
        self.zoom = 1.0;
        if self.view == View::Review {
            self.view = View::Map;
        }
    }

    /// Escape / Up (upstream `Msg.Up`): leave review, else clear
    /// the manual selection, else close the card, else go up.
    fn go_up(&mut self) {
        if self.view == View::Review {
            self.view = View::Map;
            return;
        }
        if !self.manual.is_empty() {
            self.manual.clear();
            self.note = None;
            return;
        }
        if self.inspect.take().is_some() {
            self.inspect_armed = false;
            self.note = None;
            return;
        }
        if let Some(parent) = self.stack[..self.stack.len().saturating_sub(1)].last().cloned() {
            self.enter_path(&parent);
        } else if !self.stack.is_empty() {
            let root = crate::platform::real_root(&self.root_path);
            self.enter_path(&root);
        }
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
        self.inspect_armed = false;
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
                this.ebb = 0.95;
                this.space = space_of(&this.root_path);
                this.scan_current(cx);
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

    /// Manual-selection eligibility for one path (folder node or
    /// loose file), engine rules; hint text is upstream's.
    fn manual_item_for_path(&self, path: &Path) -> Result<ManualItem, &'static str> {
        let disk = self.disk.clone().ok_or("Protected item or outside your home folder.")?;
        let parent = path.parent().unwrap_or(&disk.root.path).to_path_buf();
        let ancestors = self.ancestor_chain_to(&disk, &parent);
        let focus = self.current(&disk).path.clone();
        let home =
            crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
        if let Some(node) = find_node(&disk.root, path) {
            manual_trash_eligibility(
                ManualNode::Folder(node),
                &ancestors,
                &disk.root.path,
                &focus,
                &home,
            )
        } else if let Some(file) = find_node(&disk.root, &parent)
            .and_then(|node| node.loose.iter().find(|file| file.path == path))
        {
            manual_trash_eligibility(
                ManualNode::File(file),
                &ancestors,
                &disk.root.path,
                &focus,
                &home,
            )
        } else {
            Err("Protected item or outside your home folder.")
        }
    }

    /// Whether manual selection may start/extend now (upstream
    /// `can_select_item` UI gates): not trees, not matches-only,
    /// not scanning/busy/reviewing. Upstream is macOS-only; this
    /// port keeps Unix (Linux Trash backend exists).
    fn manual_allowed(&self) -> bool {
        !self.filter.trees
            && !self.matches_only
            && !self.scanning
            && !self.busy
            && self.view != View::Review
            && !cfg!(windows)
    }

    /// Extend-click: toggle a tile in the manual selection.
    /// A cleanup item that `can_trash` accepts may join through
    /// the same list (upstream union); the panel then reviews it.
    fn toggle_manual(&mut self, tile: &Tile) {
        if !self.manual_allowed() {
            return;
        }
        let Some(path) = tile.path().map(|path| path.to_path_buf()) else {
            return;
        };
        if let Some(index) = self.manual.iter().position(|item| item.path == path) {
            self.manual.remove(index);
            self.note = None;
            return;
        }
        if manual_selection_conflicts(&self.manual, &path) {
            self.note = Some("Select the folder or its contents.".to_string());
            return;
        }
        // Picked-first rule (upstream select_tile Extend): an
        // existing card joins the selection before the new tile.
        if self.manual.is_empty()
            && let Some(picked) = self.inspect.as_ref().map(|i| i.path.clone())
            && picked != path
            && let Ok(item) = self.manual_item_for_path(&picked)
        {
            self.manual.push(item);
            self.inspect = None;
            if manual_selection_conflicts(&self.manual, &path) {
                self.note = Some("Select the folder or its contents.".to_string());
                return;
            }
        }
        match self.manual_item_for_path(&path) {
            Ok(item) => {
                self.manual.push(item);
                self.inspect = None;
                self.note = None;
            }
            Err(hint) => {
                // Suggested-cleanup union: a trashable item joins
                // as a manual row with its scanned identity.
                let joined = self.disk.as_ref().and_then(|disk| {
                    disk.items
                        .iter()
                        .find(|item| item.path == path && can_trash(item, &disk.root.path))
                        .map(|item| ManualItem {
                            path: item.path.clone(),
                            bytes: item.bytes,
                            identity: item.identity,
                            target: crate::engine::trash::ManualTarget::Folder {
                                files: find_node(&disk.root, &path)
                                    .map(|node| node.files)
                                    .unwrap_or(0),
                            },
                        })
                });
                match joined {
                    Some(item) => {
                        self.manual.push(item);
                        self.inspect = None;
                        self.note = None;
                    }
                    None => self.note = Some(hint.to_string()),
                }
            }
        }
    }

    /// Delete/Backspace or Review: open the review panel for the
    /// manual selection, the bulk selection, or the picked card
    /// (upstream `review_selection` / `can_review`).
    fn review_selection(&mut self) {
        if self.busy || self.scanning {
            return;
        }
        if !self.manual.is_empty() || !self.selection.is_empty() {
            self.view = View::Review;
            self.inspect_armed = false;
            return;
        }
        if let Some(picked) = self.inspect.as_ref().map(|i| i.path.clone()) {
            if let Ok(item) = self.manual_item_for_path(&picked) {
                self.manual = vec![item];
                self.inspect = None;
                self.view = View::Review;
            } else if let Some(disk) = &self.disk
                && disk
                    .items
                    .iter()
                    .any(|item| item.path == picked && can_trash(item, &disk.root.path))
            {
                self.selection.clear();
                self.selection.toggle(&picked);
                self.inspect = None;
                self.view = View::Review;
            }
        }
    }

    /// Single press on the review screen moves (upstream
    /// `MoveBulk`): manual rows via `move_manual_selection`,
    /// bulk rows via `move_selection`, whole-selection
    /// revalidation engine-side before the first move.
    fn move_review(&mut self, cx: &mut Context<Self>) {
        if self.manual.is_empty() {
            self.move_to_trash(cx);
            return;
        }
        if self.busy || self.scanning {
            return;
        }
        self.busy = true;
        let items = std::mem::take(&mut self.manual);
        // Rows that are suggested-cleanup items move through the
        // bulk validator; personal rows through the manual one.
        let disk = self.disk.clone();
        cx.spawn(async move |this, cx| {
            let outcomes = cx
                .background_spawn(async move {
                    let home = crate::platform::home_dir()
                        .unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
                    #[cfg(target_os = "linux")]
                    let extra = crate::engine::classify::linux_extra_roots();
                    #[cfg(not(target_os = "linux"))]
                    let extra: Vec<PathBuf> = Vec::new();
                    let (bulk, personal): (Vec<_>, Vec<_>) = match &disk {
                        Some(disk) => items.into_iter().partition(|item| {
                            disk.items.iter().any(|candidate| {
                                candidate.path == item.path
                                    && can_trash(candidate, &disk.root.path)
                            })
                        }),
                        None => (Vec::new(), items),
                    };
                    let mut outcomes = Vec::new();
                    if let Some(disk) = &disk
                        && !bulk.is_empty()
                    {
                        let refs: Vec<&crate::engine::scan::Item> = bulk
                            .iter()
                            .filter_map(|item| {
                                disk.items.iter().find(|c| c.path == item.path)
                            })
                            .collect();
                        outcomes.extend(move_selection(
                            &refs,
                            &disk.root.path,
                            &home,
                            &extra,
                            &crate::platform::SystemTrash,
                        ));
                    }
                    if !personal.is_empty() {
                        outcomes.extend(move_manual_selection(
                            &personal,
                            &home,
                            &extra,
                            &crate::platform::SystemTrash,
                        ));
                    }
                    outcomes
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
                } else {
                    format!("{} moved · {failed} failed.", size_text(moved))
                });
                if moved > 0
                    && let Some(home) = crate::platform::home_dir()
                {
                    clear_summary(&home);
                }
                this.view = View::Map;
                this.ebb = 0.95;
                this.space = space_of(&this.root_path);
                this.scan_current(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Inspect card Move to Trash (upstream `Drain`): first press
    /// arms ("Confirm move to Trash"), second moves the one item.
    fn drain_inspect(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.scanning {
            return;
        }
        let Some(picked) = self.inspect.as_ref().map(|i| i.path.clone()) else {
            return;
        };
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let Some(item) = disk
            .items
            .iter()
            .find(|item| item.path == picked && can_trash(item, &disk.root.path))
            .cloned()
        else {
            return;
        };
        if !self.inspect_armed {
            self.inspect_armed = true;
            cx.notify();
            return;
        }
        self.inspect_armed = false;
        self.busy = true;
        let root = disk.root.path.clone();
        let bytes = item.bytes;
        cx.spawn(async move |this, cx| {
            let outcomes = cx
                .background_spawn(async move {
                    let home = crate::platform::home_dir()
                        .unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
                    #[cfg(target_os = "linux")]
                    let extra = crate::engine::classify::linux_extra_roots();
                    #[cfg(not(target_os = "linux"))]
                    let extra: Vec<PathBuf> = Vec::new();
                    move_selection(&[&item], &root, &home, &extra, &crate::platform::SystemTrash)
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match outcomes.first().map(|outcome| &outcome.result) {
                    Some(Ok(())) => {
                        this.note = Some(format!(
                            "{} is in the Trash. Empty it to free the space.",
                            size_text(bytes)
                        ));
                        this.inspect = None;
                        if let Some(home) = crate::platform::home_dir() {
                            clear_summary(&home);
                        }
                        this.ebb = 0.95;
                        this.space = space_of(&this.root_path);
                        this.scan_current(cx);
                    }
                    Some(Err(problem)) => this.note = Some(problem.clone()),
                    None => {}
                }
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
                    let result = match &snapshot.release {
                        Some(release) => crate::engine::updates::upgrade_homebrew_verified(
                            &SystemRunner,
                            kind,
                            token,
                            &snapshot.current_version,
                            release,
                        ),
                        None => Err(crate::engine::updates::ErrorKind::Provider),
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
        if mode == self.mode && !self.flow_replay {
            return;
        }
        self.mode = mode;
        self.spread.open = mode == MaterialMode::ThreeD;
        self.flow_overview = false;
        self.flow_replay = false;
        self.turn_drag = None;
        self.inspect_armed = false;
        self.hover = None;
        self.hover_path = None;
        cx.notify();
    }

    #[allow(dead_code)] // menu-bar scan cancel path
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
        // Zoom gate: 0.36s folder transition (upstream advance).
        if self.zoom < 1.0 {
            self.zoom = (self.zoom + dt / 0.36).min(1.0);
            moving = true;
        }
        // Ebb: drained vessel lingers 0.95s while liquid runs out.
        if self.ebb > 0.0 {
            self.ebb -= dt;
            moving = true;
        }
        // Shown total eases to the true total (upstream: exp -6dt,
        // snap within 5 MB).
        if (self.shown_goal - self.shown_total).abs() > 5.0e6 {
            self.shown_total +=
                (self.shown_goal - self.shown_total) * (1.0 - (-dt * 6.0).exp());
            moving = true;
        } else {
            self.shown_total = self.shown_goal;
        }
        // Category bars ease to share, stir decays (upstream
        // advance_bars: ease exp -10dt, decay exp -2.8dt).
        if !self.filter.trees {
            let ease = 1.0 - (-dt * 10.0).exp() as f32;
            let decay = (-dt * 2.8).exp() as f32;
            for index in 0..15 {
                let target = self.bar_targets[index];
                let change = target - self.bar_share[index];
                if change.abs() > 0.0005 {
                    self.bar_share[index] += change * ease;
                    self.bar_stir[index] =
                        self.bar_stir[index].max((change.abs() * 4.0).min(1.0));
                    moving = true;
                } else {
                    self.bar_share[index] = target;
                }
                self.bar_stir[index] *= decay;
                if self.bar_stir[index] > 0.01 {
                    moving = true;
                } else {
                    self.bar_stir[index] = 0.0;
                }
            }
        }
        if self.search_focused {
            self.search_blink += dt;
            moving = true;
        }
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
                // Hero title/detail (upstream label): item title,
                // detail is "Git worktree" or the folder name,
                // age blank while scanning.
                let (hero_title, hero_detail) = if cell.is_item {
                    match disk.items.iter().find(|item| item.path == cell.path) {
                        Some(item) => {
                            let detail = if item.kind == Kind::Tree {
                                "Git worktree".to_string()
                            } else {
                                cell.name.clone()
                            };
                            let age = if self.scanning {
                                String::new()
                            } else {
                                format!(
                                    "  ·  {}",
                                    age_text(now.saturating_sub(item.newest) / 86_400)
                                )
                            };
                            (item_title(item, &disk.root.path), format!("{detail}{age}"))
                        }
                        None => (cell.name.clone(), String::new()),
                    }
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
                            display_path(&cell.path),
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
                    is_rest: cell.is_rest,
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
                let is_rest = matches!(target, TileTarget::Rest);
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
                    is_rest,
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
        // Review blocks the map (upstream Press during review).
        if self.view == View::Review || self.busy {
            cx.notify();
            return;
        }
        if self.zoom < 0.55 && self.paint_mode() != MaterialMode::ThreeD {
            return;
        }
        let tile = self.tile_at(event.position);
        // Gestures (upstream look.blood): macOS ctrl = menu,
        // cmd = extend; Linux/Windows ctrl = extend (port).
        let extend = if cfg!(target_os = "macos") {
            event.modifiers.platform
        } else {
            event.modifiers.control || event.modifiers.platform
        };
        if cfg!(target_os = "macos") && event.modifiers.control {
            if let Some(tile) = tile {
                self.open_menu(&tile, event.position);
            }
            cx.notify();
            return;
        }
        if extend {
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
        match tile {
            Some(tile) if tile.path().is_some() => {
                self.activate_tile(tile, event.click_count, cx)
            }
            // Click empty/REST clears picked + selection.
            _ => {
                self.inspect = None;
                self.inspect_armed = false;
                self.manual.clear();
                self.selection.clear();
                self.note = None;
                cx.notify();
            }
        }
    }

    fn on_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(drag) = self.turn_drag.take()
            && !drag.moved
        {
            match drag.pending {
                Some((tile, click_count)) if tile.path().is_some() => {
                    self.activate_tile(tile, click_count, cx)
                }
                _ => {
                    self.inspect = None;
                    self.inspect_armed = false;
                    cx.notify();
                }
            }
        }
    }

    /// Click a tile: pick/inspect; double-click enters only when
    /// the tile was already picked (upstream select_tile Open).
    fn activate_tile(&mut self, tile: Tile, click_count: usize, cx: &mut Context<Self>) {
        if self.view == View::Review {
            return;
        }
        if let Some(path) = tile.path().map(|path| path.to_path_buf()) {
            for ((_, key), liquid) in self.liquid_motion.iter_mut() {
                if *key == path {
                    liquid.splash(tile.rect.w * 0.5, 150.0);
                }
            }
        }
        if tile.bytes == 0 {
            return;
        }
        self.inspect_armed = false;
        self.note = None;
        if !self.manual.is_empty() {
            self.manual.clear();
        }
        let now = now_secs();
        match tile.target {
            TileTarget::Dir(path) => {
                let picked = self
                    .inspect
                    .as_ref()
                    .is_some_and(|inspect| inspect.path == path);
                if click_count >= 2 && picked {
                    let enter = tile.enter_path.clone().unwrap_or_else(|| path.clone());
                    self.inspect = None;
                    self.flow_overview = false;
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
                self.hover = None;
                self.hover_path = None;
                cx.notify();
                return;
            }
        }
        if self.view == View::Review {
            return;
        }
        let tile = self.tile_at(event.position);
        // Hover splash/stir on wet tiles, contact light on dry.
        if let Some(tile) = &tile
            && let Some(path) = tile.path().map(|path| path.to_path_buf())
        {
            for ((_, key), liquid) in self.liquid_motion.iter_mut() {
                if *key == path && tile.level > 0.0 {
                    liquid.splash(tile.rect.w * 0.5, 36.0);
                }
            }
        }
        let hover = tile
            .as_ref()
            .filter(|tile| tile.path().is_some())
            .map(|tile| tile.hover.clone());
        let hover_path = tile.and_then(|tile| tile.path().map(|path| path.to_path_buf()));
        if hover != self.hover || hover_path != self.hover_path {
            self.hover = hover;
            self.hover_path = hover_path;
            cx.notify();
        }
    }

    fn open_menu(&mut self, tile: &Tile, position: Point<Pixels>) {
        let (path, is_dir) = match &tile.target {
            TileTarget::Dir(path) => (path.clone(), true),
            TileTarget::File(_, path, _, _) => (path.clone(), false),
            TileTarget::Rest => return,
        };
        // Pick the menu target (upstream Menu gesture selects),
        // unless it is already in the manual selection.
        if !self.manual.iter().any(|item| item.path == path)
            && let Some(disk) = &self.disk
        {
            let now = now_secs();
            self.inspect = if is_dir {
                find_node(&disk.root, &path).map(|node| inspect_node(node, &disk.root.path, now))
            } else {
                None
            };
            self.inspect_armed = false;
        }
        self.menu = Some((
            f32::from(position.x),
            f32::from(position.y),
            path,
            is_dir,
        ));
    }

    fn on_right_click(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.view == View::Review {
            return;
        }
        if let Some(tile) = self.tile_at(event.position) {
            self.open_menu(&tile, event.position);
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
        let key = event.keystroke.key.as_str();
        // Search editing first (ignored while scanning, upstream
        // Search): cursor, selection, clipboard, blink reset.
        if self.search_focused && !modifiers.control && !modifiers.platform {
            if !self.scanning {
                self.search_blink = 0.0;
                let query = &mut self.filter.query;
                self.search_cursor = self.search_cursor.min(query.len());
                let selection = self.search_anchor.map(|anchor| {
                    let (lo, hi) = if anchor <= self.search_cursor {
                        (anchor, self.search_cursor)
                    } else {
                        (self.search_cursor, anchor)
                    };
                    (lo.min(query.len()), hi.min(query.len()))
                });
                let mut edited = false;
                match key {
                    "backspace" => {
                        if let Some((lo, hi)) = selection.filter(|(lo, hi)| lo < hi) {
                            query.replace_range(lo..hi, "");
                            self.search_cursor = lo;
                        } else if self.search_cursor > 0 {
                            let prev = query[..self.search_cursor]
                                .char_indices()
                                .next_back()
                                .map(|(index, _)| index)
                                .unwrap_or(0);
                            query.replace_range(prev..self.search_cursor, "");
                            self.search_cursor = prev;
                        }
                        self.search_anchor = None;
                        edited = true;
                    }
                    "delete" => {
                        if let Some((lo, hi)) = selection.filter(|(lo, hi)| lo < hi) {
                            query.replace_range(lo..hi, "");
                            self.search_cursor = lo;
                        } else if self.search_cursor < query.len() {
                            let next = query[self.search_cursor..]
                                .char_indices()
                                .nth(1)
                                .map(|(index, _)| self.search_cursor + index)
                                .unwrap_or(query.len());
                            query.replace_range(self.search_cursor..next, "");
                        }
                        self.search_anchor = None;
                        edited = true;
                    }
                    "left" | "right" | "home" | "end" => {
                        if modifiers.shift && self.search_anchor.is_none() {
                            self.search_anchor = Some(self.search_cursor);
                        }
                        if !modifiers.shift {
                            self.search_anchor = None;
                        }
                        self.search_cursor = match key {
                            "left" => query[..self.search_cursor]
                                .char_indices()
                                .next_back()
                                .map(|(index, _)| index)
                                .unwrap_or(0),
                            "right" => query[self.search_cursor..]
                                .char_indices()
                                .nth(1)
                                .map(|(index, _)| self.search_cursor + index)
                                .unwrap_or(query.len()),
                            "home" => 0,
                            _ => query.len(),
                        };
                    }
                    "escape" => {
                        // Escape is Up, even from the search field.
                        self.search_focused = false;
                        self.search_anchor = None;
                        if self.menu.take().is_none() {
                            self.go_up();
                        }
                    }
                    "enter" => {
                        self.search_focused = false;
                        self.search_anchor = None;
                    }
                    _ => {
                        if let Some(text) = &event.keystroke.key_char
                            && !text.is_empty()
                            && !text.chars().any(|ch| ch.is_control())
                        {
                            if let Some((lo, hi)) = selection.filter(|(lo, hi)| lo < hi) {
                                query.replace_range(lo..hi, text);
                                self.search_cursor = lo + text.len();
                            } else {
                                query.insert_str(self.search_cursor, text);
                                self.search_cursor += text.len();
                            }
                            self.search_anchor = None;
                            edited = true;
                        }
                    }
                }
                if edited {
                    let cursor = self.search_cursor;
                    self.filter_changed();
                    self.search_cursor = cursor.min(self.filter.query.len());
                }
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if modifiers.control || modifiers.platform {
            match key {
                "r" => {
                    if !self.busy {
                        self.start_scan(cx);
                    }
                    cx.stop_propagation();
                }
                "o" => {
                    // macOS cmd-O opens the picked/focus folder;
                    // Linux/Windows ctrl-O browses (upstream).
                    if cfg!(target_os = "macos") {
                        let path = self
                            .inspect
                            .as_ref()
                            .map(|inspect| inspect.path.clone())
                            .unwrap_or_else(|| {
                                self.stack
                                    .last()
                                    .cloned()
                                    .unwrap_or_else(|| self.root_path.clone())
                            });
                        std::thread::spawn(move || {
                            crate::platform::open_path(&path);
                        });
                    } else if !self.busy {
                        self.pick_folder(cx);
                    }
                    cx.stop_propagation();
                }
                "c" if modifiers.alt && cfg!(target_os = "macos") => {
                    if let Some(inspect) = &self.inspect {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            crate::platform::usual_path(&inspect.path)
                                .to_string_lossy()
                                .into_owned(),
                        ));
                    }
                    cx.stop_propagation();
                }
                // Search clipboard/selection while focused.
                "a" if self.search_focused => {
                    self.search_anchor = Some(0);
                    self.search_cursor = self.filter.query.len();
                    cx.notify();
                    cx.stop_propagation();
                }
                "c" if self.search_focused => {
                    if let Some(anchor) = self.search_anchor {
                        let (lo, hi) = if anchor <= self.search_cursor {
                            (anchor, self.search_cursor)
                        } else {
                            (self.search_cursor, anchor)
                        };
                        if lo < hi {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                self.filter.query[lo..hi].to_string(),
                            ));
                        }
                    }
                    cx.stop_propagation();
                }
                "x" if self.search_focused && !self.scanning => {
                    if let Some(anchor) = self.search_anchor {
                        let (lo, hi) = if anchor <= self.search_cursor {
                            (anchor, self.search_cursor)
                        } else {
                            (self.search_cursor, anchor)
                        };
                        if lo < hi {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                self.filter.query[lo..hi].to_string(),
                            ));
                            self.filter.query.replace_range(lo..hi, "");
                            self.search_cursor = lo;
                            self.search_anchor = None;
                            let cursor = lo;
                            self.filter_changed();
                            self.search_cursor = cursor;
                            cx.notify();
                        }
                    }
                    cx.stop_propagation();
                }
                "v" if self.search_focused && !self.scanning => {
                    if let Some(text) = cx
                        .read_from_clipboard()
                        .and_then(|item| item.text())
                        .filter(|text| !text.is_empty())
                    {
                        let text: String =
                            text.chars().filter(|ch| !ch.is_control()).collect();
                        let cursor = self.search_cursor.min(self.filter.query.len());
                        self.filter.query.insert_str(cursor, &text);
                        self.search_cursor = cursor + text.len();
                        self.search_anchor = None;
                        let cursor = self.search_cursor;
                        self.filter_changed();
                        self.search_cursor = cursor.min(self.filter.query.len());
                        cx.notify();
                    }
                    cx.stop_propagation();
                }
                "backspace" | "delete"
                    if cfg!(target_os = "macos")
                        && (self.inspect.is_some() || !self.manual.is_empty())
                        && self.view != View::Review =>
                {
                    self.review_selection();
                    cx.notify();
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        match key {
            "escape" => {
                if self.menu.take().is_none() {
                    self.go_up();
                }
                cx.notify();
                cx.stop_propagation();
            }
            // Delete/Backspace review the picked/manual selection
            // (upstream macOS; port keeps it on Unix).
            "delete" | "backspace"
                if (self.inspect.is_some() || !self.manual.is_empty())
                    && self.view != View::Review =>
            {
                self.review_selection();
                cx.notify();
                cx.stop_propagation();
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
        // Left column carries header/tools/map/footer; the 340pt
        // panel runs the full height on the right (upstream
        // PANEL_W/TOP_H/FOOT_H/PAD). No full-screen cleanup view:
        // Review folders toggles the sidebar checklist (E14).
        let map_w = (width - SIDEBAR_W - 16.0).max(100.0);
        let map_area = Rect::new(
            0.0,
            0.0,
            map_w as f64,
            (height
                - HEADER_H
                - TOOLBAR_H
                - if self.show_volumes { VOLUMES_H } else { 0.0 }
                - FOOTER_H)
                .max(0.0) as f64,
        );
        let animating = self.advance_animations();
        self.build_tiles(map_area);
        // Zoom transition: scale/alpha the painted tiles around
        // the map centre (approximation of upstream gate carry).
        if self.zoom < 1.0 && self.paint_mode() != MaterialMode::ThreeD {
            let left = 1.0 - self.zoom;
            let e = 1.0 - left * left * left * left;
            let depth = if self.zoom_inward { e } else { 1.0 - e };
            let factor = 0.86 + 0.14 * depth;
            let (cx0, cy0) = (map_area.w / 2.0, map_area.h / 2.0);
            for tile in &mut self.tiles {
                tile.rect = Rect::new(
                    cx0 + (tile.rect.x - cx0) * factor,
                    cy0 + (tile.rect.y - cy0) * factor,
                    tile.rect.w * factor,
                    tile.rect.h * factor,
                );
                tile.alpha *= (0.35 + 0.65 * e) as f32;
            }
        }
        let fading = self.tiles.iter().any(|tile| tile.seen < 0.999);
        if animating || fading || self.scanning {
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
        self.shown_goal = matched_bytes as f64;
        if self.shown_total == 0.0 && !self.scanning {
            // First settled frame after launch/rescan ease starts
            // from the goal only when nothing is animating yet.
        }
        let bar_most = sums.iter().map(|sum| sum.0).max().unwrap_or(1).max(1);
        for (index, sum) in sums.iter().enumerate() {
            self.bar_targets[index] = sum.0 as f32 / bar_most as f32;
        }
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

        // Header geometry (upstream crumbs): macOS buttons 88,
        // brand 135/94 by map width, nav pills Linux/Windows
        // only (210 reserved), Flat|3D 120/98 compact, Rescan 80.
        let locations = cfg!(any(target_os = "linux", windows));
        let compact = locations && map_w < 650.0;
        let buttons_w = if cfg!(target_os = "macos") {
            MAC_BUTTONS_W
        } else {
            0.0
        };
        let brand_w = if map_w > 720.0 { 135.0 } else { 94.0 };
        let trail_w = (map_w
            - buttons_w
            - 80.0
            - if compact { 98.0 } else { 120.0 }
            - if locations { 210.0 } else { 0.0 }
            - brand_w
            - 4.0)
            .max(60.0);
        let wordmark_px = if map_w > 720.0 { 32.0 } else { 23.0 };
        let show_drop = !cfg!(target_os = "macos") || paint_mode == MaterialMode::ThreeD;

        // Breadcrumb (upstream path_links): visible count and
        // per-link measured fit, "… ›" when the middle is cut.
        let mut crumbs: Vec<(String, usize)> = vec![(root_name.clone(), 0)];
        for (depth, path) in self.stack.iter().enumerate() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            crumbs.push((name, depth + 1));
        }
        let crumb_count = crumbs.len();
        let crumb_px = if trail_w > 400.0 { 15.0 } else { 12.0 };
        let visible = crumb_count.min(
            (if !cfg!(target_os = "macos") && trail_w < 190.0 {
                1usize
            } else {
                2
            })
            .max((trail_w / 122.0) as usize),
        );
        let each = (trail_w - 12.0) / visible.max(1) as f32
            - if !cfg!(target_os = "macos") && visible == 1 {
                0.0
            } else {
                26.0
            };
        let first_visible = crumb_count + 1 - visible;
        let crumb_elements: Vec<AnyElement> = crumbs
            .into_iter()
            .filter(|(_, depth)| *depth == 0 || *depth >= first_visible)
            .flat_map(|(label, depth)| {
                let current = depth + 1 == crumb_count;
                let separator: AnyElement = div()
                    .text_size(px(crumb_px))
                    .text_color(bone(0.3))
                    .child(if depth == 0 {
                        ""
                    } else if depth > 1 && depth == first_visible {
                        "… ›"
                    } else {
                        "›"
                    })
                    .into_any_element();
                let label = fit_measured(
                    crate::fonts::Face::SansSemiBold,
                    &label,
                    crumb_px as f64,
                    each.max(20.0) as f64,
                    FitCut::Middle,
                );
                let crumb: AnyElement = div()
                    .id(("crumb", depth))
                    .px(px(6.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .text_size(px(crumb_px))
                    .font_weight(if current {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(bone(if current { 0.95 } else { 0.78 }))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(LIFTED_HEX)).text_color(rgb(BONE_HEX)))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        let target = if depth == 0 {
                            crate::platform::real_root(&this.root_path)
                        } else {
                            this.stack[depth - 1].clone()
                        };
                        this.enter_path(&target);
                        this.inspect = None;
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

        // Search label with cursor/selection/blink (E16).
        let blink_on = (self.search_blink * 2.0) as u64 % 2 == 0;
        let search_label = if self.filter.query.is_empty() {
            if self.search_focused {
                if blink_on { "|".to_string() } else { String::new() }
            } else if self.filter.trees {
                "Search worktree paths".to_string()
            } else if map_w < 600.0 {
                "Search paths or types".to_string()
            } else {
                "Search cleanup paths or categories".to_string()
            }
        } else if self.search_focused {
            let cursor = self.search_cursor.min(self.filter.query.len());
            let (before, after) = self.filter.query.split_at(cursor);
            format!("{before}{}{after}", if blink_on { "|" } else { "" })
        } else {
            self.filter.query.clone()
        };
        let filter_active = self.filter.active() || self.matches_only;
        let nav_busy = self.busy && !self.scanning;

        // Header: brand, crumbs, navigation (Linux/Windows),
        // Flat | 3D, Rescan (hidden while busy/scanning).
        let header = div()
            .h(px(HEADER_H))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .pl(px(buttons_w))
            .child(
                div()
                    .w(px(brand_w))
                    .h(px(44.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .children(show_drop.then(|| {
                        div()
                            .w(px(wordmark_px * 0.94))
                            .h(px(wordmark_px))
                            .child(
                                canvas(
                                    |_bounds, _window, _cx| {},
                                    move |bounds, _state, window, _cx| {
                                        paint_drop_logo(bounds, None, window);
                                    },
                                )
                                .size_full(),
                            )
                            .into_any_element()
                    }))
                    .child(
                        div()
                            .font_family(SERIF_FAMILY)
                            .text_size(px(wordmark_px))
                            .text_color(rgb(BONE_HEX))
                            .child("Leech"),
                    ),
            )
            .child(
                div()
                    .w(px(trail_w))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .overflow_hidden()
                    .children(crumb_elements),
            )
            .children((locations && !nav_busy).then(|| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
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
                            if cfg!(windows) {
                                this.pick_folder(cx);
                            } else {
                                this.show_volumes = !this.show_volumes;
                                if this.show_volumes {
                                    this.volumes = list_volumes();
                                    if this.volumes.is_empty() {
                                        this.note =
                                            Some("Could not read mounted volumes.".to_string());
                                        this.show_volumes = false;
                                    }
                                }
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        button("home", "Home".to_string(), false)
                            .w(px(52.0))
                            .h(px(26.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                match crate::platform::home_dir() {
                                    Some(home) => this.set_root(home, cx),
                                    None => {
                                        this.note =
                                            Some("Your home folder is not set.".to_string());
                                        cx.notify();
                                    }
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
                    .into_any_element()
            }))
            .children((locations && nav_busy).then(|| {
                div().w(px(206.0)).h(px(26.0)).into_any_element()
            }))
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
                .w(px(if compact { 38.0 } else { 60.0 }))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.set_mode(MaterialMode::ThreeD, cx);
                })),
            )
            .children((!self.busy && !self.scanning).then(|| {
                button("rescan", "Rescan".to_string(), false)
                    .w(px(72.0))
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.start_scan(cx);
                    }))
                    .into_any_element()
            }))
            .children((self.busy || self.scanning).then(|| {
                div().w(px(72.0)).h(px(26.0)).into_any_element()
            }));

        // Tools row: scanning progress replaces search/layout
        // (upstream); else search pill + Reset + All/Matches.
        let scan_elapsed = self
            .scan_started
            .map(|started| started.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let toolbar = if self.scanning {
            div()
                .h(px(TOOLBAR_H))
                .flex()
                .flex_row()
                .items_center()
                .pb_2()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.68))
                        .child(format!("Scanning folders…    {scan_elapsed:.1} s")),
                )
        } else {
            div()
                .h(px(TOOLBAR_H))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .pb_2()
                .child(
                    div()
                        .id("search")
                        .w(px((map_w - 287.0).min(372.0).max(120.0)))
                        .h(px(32.0))
                        .flex()
                        .items_center()
                        .px(px(11.0))
                        .rounded(px(8.0))
                        .bg(rgb(SOLID_HEX))
                        .border_1()
                        .border_color(rgb(if self.filter.query.is_empty() {
                            SEARCH_BORDER_HEX
                        } else {
                            0x98515a
                        }))
                        .cursor_text()
                        .text_size(px(13.0))
                        .text_color(bone(if self.filter.query.is_empty() {
                            0.64
                        } else {
                            1.0
                        }))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.search_focused = true;
                            this.search_cursor = this.filter.query.len();
                            this.search_anchor = None;
                            this.search_blink = 0.0;
                            this.focus_handle.focus(window, cx);
                            cx.notify();
                        }))
                        .child(search_label),
                )
                .children(filter_active.then(|| {
                    button("reset-filters", "Reset".to_string(), false)
                        .w(px(58.0))
                        .h(px(30.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.filter.reset();
                            this.matches_only = false;
                            this.search_cursor = 0;
                            this.search_anchor = None;
                            this.filter_changed();
                            this.matches_only = false;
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
                                    if this.matches_only {
                                        this.matches_only = false;
                                        this.filter_changed();
                                        this.matches_only = false;
                                        cx.notify();
                                    }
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
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                if !this.matches_only {
                                    this.matches_only = true;
                                    this.filter_changed();
                                    this.matches_only = true;
                                    cx.notify();
                                }
                            })),
                        ),
                )
        };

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
                                                    crate::platform::open_url(&url);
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

        // Map canvas with mouse/drop wiring.
        let drop_hover = self.drop_hover;
        let picked_path = self.inspect.as_ref().map(|inspect| inspect.path.clone());
        let flow_hint = if paint_mode == MaterialMode::ThreeD && self.spread.spread > 0.9 {
            Some(if self.flow_large {
                "Bright tiles show files of 1 GB or more"
            } else {
                "Drag to turn   ·   Double-click to open a folder"
            })
        } else {
            None
        };
        // Empty-map state (upstream map()): verbatim strings.
        let empty_text = if tiles.is_empty() && !self.scanning {
            Some(if self.matches_only {
                "No matches here. Reset the filters or choose a parent folder.".to_string()
            } else if scope_bytes == 0 {
                "No files to show".to_string()
            } else {
                format!("{} in small files", size_text(scope_bytes))
            })
        } else {
            None
        };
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
            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                if !hovered {
                    // Leave clears hover + drag (upstream Leave).
                    this.hover = None;
                    this.hover_path = None;
                    this.turn_drag = None;
                    cx.notify();
                }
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
                            picked_path.as_deref(),
                            flow_hint,
                            bounds,
                            window,
                            cx,
                        );
                    },
                )
                .size_full(),
            )
            .children(empty_text.map(|text| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(bone(0.76))
                    .child(text)
                    .into_any_element()
            }))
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

        // Footer (upstream foot): priority trees > matches >
        // filter > denied > mac hint/red line; hover overrides
        // both sides; note lives in the panel, not here.
        let denied = disk.as_ref().map(|disk| disk.denied).unwrap_or(0);
        let hover_tile = self.hover_path.as_ref().and_then(|path| {
            self.tiles
                .iter()
                .find(|tile| tile.path() == Some(path.as_path()))
                .cloned()
        });
        let (mut hint, mut right_text) = if paint_mode == MaterialMode::ThreeD {
            (
                "Drag to turn · Click to select".to_string(),
                String::new(),
            )
        } else {
            let left = if self.filter.trees {
                "Worktree sizes include source files. Review each one.".to_string()
            } else if self.matches_only {
                "Area shows matching folder sizes".to_string()
            } else if self.filter.active() {
                "Red shows matches in the full folder".to_string()
            } else if denied > 0 && !self.scanning {
                if cfg!(windows) {
                    format!(
                        "Windows could not read all entries in {} folders.",
                        count_text(denied)
                    )
                } else if cfg!(target_os = "linux") {
                    format!(
                        "Could not read all entries in {} folders.",
                        count_text(denied)
                    )
                } else {
                    format!(
                        "macOS kept {} folders private. Full Disk Access shows them.",
                        count_text(denied)
                    )
                }
            } else if cfg!(target_os = "macos") && !self.scanning {
                "Click to select · Double-click a folder to open · ⌘-click to add".to_string()
            } else {
                "Red is what your tools can build or download again.".to_string()
            };
            let right = if self.scanning {
                String::new()
            } else {
                disk.as_ref()
                    .map(|disk| {
                        format!(
                            "{} files in {:.1} s",
                            count_text(disk.files),
                            self.scan_seconds
                        )
                    })
                    .unwrap_or_default()
            };
            (left, right)
        };
        if let Some(tile) = &hover_tile
            && let Some(path) = tile.path()
        {
            hint = display_path(path);
            if matches!(tile.target, TileTarget::Dir(_)) {
                hint = format!("Double-click to open   ·   {hint}");
            }
            right_text = if let Some(kind) = tile.kind {
                format!("{} {}", size_text(tile.bytes), kind.label())
            } else if tile.level > 0.001 {
                format!(
                    "{} of {} to review",
                    size_text((tile.bytes as f64 * tile.level) as u64),
                    size_text(tile.bytes)
                )
            } else {
                size_text(tile.bytes)
            };
        }
        let right_w = crate::fonts::measure(
            crate::fonts::Face::SansMedium,
            &right_text,
            12.0,
        ) as f32;
        let hint = fit_measured(
            crate::fonts::Face::Sans,
            &hint,
            12.0,
            (map_w - right_w - 25.0).max(40.0) as f64,
            FitCut::Front,
        );
        let footer = div()
            .h(px(FOOTER_H))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .children((paint_mode == MaterialMode::ThreeD).then(|| {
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
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.replay_flow(cx);
                        })),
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
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.flow_paused = !this.flow_paused;
                            this.inspect_armed = false;
                            cx.notify();
                        })),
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
                                this.inspect_armed = false;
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
                                this.inspect_armed = false;
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            }))
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(bone(if hover_tile.is_some() { 0.86 } else { 0.6 }))
                    .child(hint),
            )
            .children(
                (matches!(
                    update_snapshot.status,
                    UpdateState::Available
                        | UpdateState::Checking
                        | UpdateState::RestartRequired
                ))
                .then(|| {
                    button(
                        "updates",
                        if update_snapshot.status == UpdateState::Checking {
                            "Checking…".to_string()
                        } else {
                            "Update available".to_string()
                        },
                        true,
                    )
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.open_updates(cx);
                    }))
                    .into_any_element()
                }),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(bone(0.86))
                    .child(right_text),
            );

        // Sidebar bottom: inspect card, largest files (3D), or
        // the bulk-cleanup checklist (upstream panel tail).
        let sidebar_page = page_size_for(height);
        let inner_w = SIDEBAR_W - 44.0;
        let bottom: AnyElement = if let Some(inspect) = self.inspect.clone() {
            // Inspect card (upstream card()): kind + Locate/Close,
            // name, ~/ path, serif size (+ mac Open/Copy Path),
            // age, remedy/hint, note, Move/Select + Reveal.
            let path = inspect.path.clone();
            let item = disk
                .as_ref()
                .and_then(|disk| disk.items.iter().find(|item| item.path == path).cloned());
            let can_move = item
                .as_ref()
                .is_some_and(|item| disk.as_ref().is_some_and(|d| can_trash(item, &d.root.path)));
            let personal = item.is_none()
                && self.manual_allowed()
                && self.manual_item_for_path(&path).is_ok();
            let locate = path.parent().map(|parent| parent.to_path_buf());
            let show_locate = locate.as_deref() != Some(scope.as_path());
            let size_label = size_text(inspect.bytes);
            let size_px = if cfg!(target_os = "macos")
                && inspect.is_dir
                && crate::fonts::measure(crate::fonts::Face::Serif, &size_label, 32.0)
                    > (inner_w - 170.0) as f64
            {
                22.0
            } else {
                32.0
            };
            let kind_label = if item.is_some() {
                inspect.kind_label.clone()
            } else if inspect.is_dir {
                "Folder".to_string()
            } else {
                "One large file".to_string()
            };
            let back_line = if let Some(item) = &item {
                if item.inspect_only {
                    "Use the package manager for cleanup".to_string()
                } else if item.kind == Kind::Tree {
                    "Review only · no files will move".to_string()
                } else if item.configured {
                    "Configured Cargo target · may be shared".to_string()
                } else {
                    item.kind.remedy().to_string()
                }
            } else if cfg!(windows) {
                "Leech cannot tell if you need it".to_string()
            } else if personal {
                if cfg!(target_os = "macos") {
                    "⌘-click to add · Delete to review".to_string()
                } else {
                    "Ctrl-click to add · Delete to review".to_string()
                }
            } else if self.filter.trees || self.matches_only {
                "Review personal items in All files.".to_string()
            } else {
                "Protected item or outside your home folder.".to_string()
            };
            let open_path = path.clone();
            let copy_path = path.clone();
            let reveal_path = path.clone();
            let select_path = path.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .px(px(16.0))
                .py(px(if height < 695.0 { 10.0 } else { 16.0 }))
                .rounded(px(12.0))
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
                                .child(kind_label),
                        )
                        .children((show_locate && locate.is_some()).then(|| {
                            plain_button("inspect-locate", "Locate".to_string())
                                .w(px(62.0))
                                .h(px(23.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    if let Some(parent) =
                                        this.inspect.as_ref().and_then(|i| {
                                            i.path.parent().map(|p| p.to_path_buf())
                                        })
                                    {
                                        let keep = this.inspect.clone();
                                        this.enter_path(&parent);
                                        this.inspect = keep;
                                    }
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .child(
                            plain_button("inspect-close", "Close".to_string())
                                .w(px(52.0))
                                .h(px(23.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.inspect = None;
                                    this.inspect_armed = false;
                                    this.note = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(fit_measured(
                            crate::fonts::Face::SansSemiBold,
                            &inspect.title,
                            15.0,
                            (inner_w - 36.0) as f64,
                            FitCut::Middle,
                        )),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(bone(0.68))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(fit_measured(
                            crate::fonts::Face::Sans,
                            &display_path(&inspect.path),
                            11.5,
                            (inner_w - 38.0) as f64,
                            FitCut::Front,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .font_family(SERIF_FAMILY)
                                .text_size(px(size_px))
                                .child(size_label),
                        )
                        .children(cfg!(target_os = "macos").then(|| {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(div().flex_1())
                                .children(inspect.is_dir.then(|| {
                                    plain_button("inspect-open", "Open".to_string())
                                        .w(px(48.0))
                                        .h(px(26.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(
                                            move |_this, _event, _window, _cx| {
                                                let path = open_path.clone();
                                                std::thread::spawn(move || {
                                                    crate::platform::open_path(&path);
                                                });
                                            },
                                        ))
                                        .into_any_element()
                                }))
                                .child(
                                    plain_button("inspect-copy", "Copy Path".to_string())
                                        .w(px(76.0))
                                        .h(px(26.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(
                                            move |_this, _event, _window, cx| {
                                                cx.write_to_clipboard(
                                                    ClipboardItem::new_string(
                                                        crate::platform::usual_path(&copy_path)
                                                            .to_string_lossy()
                                                            .into_owned(),
                                                    ),
                                                );
                                            },
                                        )),
                                )
                                .into_any_element()
                        })),
                )
                .children(
                    (item
                        .as_ref()
                        .is_some_and(|item| !self.scanning && item.kind != Kind::Tree))
                    .then(|| {
                        div()
                            .text_size(px(12.5))
                            .text_color(bone(0.72))
                            .child(format!("Last change {}", age_text(inspect.age_days)))
                            .into_any_element()
                    }),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(bone(0.72))
                        .child(back_line),
                )
                .child(div().h(px(if height < 695.0 { 6.0 } else { 12.0 })))
                .children(self.note.clone().map(|note| {
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.9))
                        .child(note)
                        .into_any_element()
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .children(personal.then(|| {
                            plain_button("inspect-select", "Select for Trash".to_string())
                                .w(px(inner_w - 34.0 - 84.0))
                                .h(px(34.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    if let Ok(item) = this.manual_item_for_path(&select_path)
                                        && !manual_selection_conflicts(&this.manual, &select_path)
                                    {
                                        this.manual.push(item);
                                        this.inspect = None;
                                        this.note = None;
                                    }
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .children((can_move && !personal).then(|| {
                            let label = if self.scanning {
                                "Scanning…".to_string()
                            } else if self.busy {
                                "Moving…".to_string()
                            } else if self.inspect_armed {
                                "Confirm move to Trash".to_string()
                            } else {
                                "Move to Trash".to_string()
                            };
                            red_button("inspect-drain", label, self.inspect_armed)
                                .w(px(inner_w - 34.0 - 84.0))
                                .h(px(34.0))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.drain_inspect(cx);
                                }))
                                .into_any_element()
                        }))
                        .child(
                            plain_button(
                                "inspect-reveal",
                                if can_move || personal {
                                    "Reveal".to_string()
                                } else if cfg!(windows) {
                                    "Show in File Explorer".to_string()
                                } else if cfg!(target_os = "linux") {
                                    "Show parent".to_string()
                                } else {
                                    "Show in Finder".to_string()
                                },
                            )
                            .w(px(if can_move || personal {
                                76.0
                            } else {
                                inner_w - 34.0
                            }))
                            .h(px(34.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.inspect_armed = false;
                                let path = reveal_path.clone();
                                std::thread::spawn(move || {
                                    crate::platform::reveal_path(&path);
                                });
                                cx.notify();
                            })),
                        ),
                )
                .into_any_element()
        } else if paint_mode == MaterialMode::ThreeD
            && !self.filter.trees
            && self.show_largest_files
        {
            // Largest files (upstream file_list): top page_size
            // files ≥1 MB (≥1 GB in large mode), pin/trace row,
            // Review folders toggles to the checklist.
            let mut files: Vec<(String, PathBuf, u64, u64)> = Vec::new();
            if let Some(disk) = &disk {
                collect_files_ui(self.current(disk), &mut files);
            }
            let floor = if self.flow_large {
                1_000_000_000
            } else {
                1_000_000
            };
            files.retain(|file| file.2 >= floor);
            files.sort_by_key(|file| std::cmp::Reverse(file.2));
            files.truncate(sidebar_page);
            let largest = files.first().map(|file| file.2).unwrap_or(1).max(1);
            let pinned = self.flow_pinned.clone();
            let rows: Vec<AnyElement> = files
                .iter()
                .enumerate()
                .map(|(index, (name, path, bytes, _modified))| {
                    let (name, path, bytes) = (name.clone(), path.clone(), *bytes);
                    let active = pinned.as_deref() == Some(path.as_path());
                    let ratio = bytes as f32 / largest as f32;
                    div()
                        .id(("largest-file", index))
                        .relative()
                        .h(px(35.0))
                        .rounded(px(5.0))
                        .bg(with_alpha(
                            rgb(if active { 0x4a0410 } else { SOLID_HEX }).into(),
                            0.85,
                        ))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(LIFTED_HEX)))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.flow_pinned = Some(path.clone());
                            this.flow_overview = false;
                            this.flow_clock = 0.0;
                            this.inspect_armed = false;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .px(px(8.0))
                                .py(px(5.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(bone(0.96))
                                        .child(fit_measured(
                                            crate::fonts::Face::SansMedium,
                                            &name,
                                            13.0,
                                            (inner_w - 99.0) as f64,
                                            FitCut::Middle,
                                        )),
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
                                .absolute()
                                .left(px(7.0))
                                .top(px(31.0))
                                .h(px(2.0))
                                .w(px((inner_w - 14.0) * ratio))
                                .bg(rgb(if active { 0xff4654 } else { 0x915b62 })),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(32.0))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(bone(0.94))
                                .child(if self.flow_large {
                                    "Files ≥ 1 GB"
                                } else {
                                    "Largest files"
                                }),
                        )
                        .child(
                            button("review-folders", "Review folders".to_string(), false)
                                .w(px(110.0))
                                .h(px(24.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.show_largest_files = false;
                                    cx.notify();
                                })),
                        ),
                )
                .children(rows.is_empty().then(|| {
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.7))
                        .child(if self.flow_large {
                            "No files of 1 GB or more"
                        } else {
                            "Files under 1 MB are grouped"
                        })
                        .into_any_element()
                }))
                .children(rows)
                .children(pinned.map(|pinned| {
                    button(
                        "inspect-pinned",
                        "Inspect selected file".to_string(),
                        false,
                    )
                    .w(px(inner_w))
                    .h(px(27.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(disk) = this.disk.clone() {
                            let modified = file_modified(&disk, &pinned);
                            let name = pinned
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let bytes = this
                                .tiles
                                .iter()
                                .find(|tile| tile.path() == Some(pinned.as_path()))
                                .map(|tile| tile.bytes)
                                .unwrap_or(0);
                            this.inspect = Some(inspect_file(
                                &name,
                                &pinned,
                                bytes,
                                modified,
                                now_secs(),
                            ));
                        }
                        cx.notify();
                    }))
                    .into_any_element()
                }))
                .into_any_element()
        } else {
            // Checklist (upstream largest()).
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
                        let room = if eligible { inner_w - 28.0 } else { inner_w };
                        let verdict = if self.filter.trees {
                            match &self.review {
                                Some((reviewed, review)) if *reviewed == path => {
                                    Some(review.verdict.clone())
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        div()
                            .id(("check-row", start + index))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .h(px(35.0))
                            .children(eligible.then(|| {
                                div()
                                    .id(("check-box", start + index))
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(if checked {
                                        FRESH_HEX
                                    } else {
                                        0x726065
                                    }))
                                    .bg(rgb(if checked { FRESH_HEX } else { SOLID_HEX }))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .cursor_pointer()
                                    .hover(move |style| {
                                        style.bg(rgb(if checked {
                                            0xf02a43
                                        } else {
                                            0x523037
                                        }))
                                    })
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            if !this.busy
                                                && !this.scanning
                                                && this.inspect.is_none()
                                            {
                                                this.selection.toggle(&path);
                                                this.inspect_armed = false;
                                                this.note = None;
                                                cx.notify();
                                            }
                                        },
                                    ))
                                    .child(if checked { "✓" } else { "" })
                                    .into_any_element()
                            }))
                            .child(
                                div()
                                    .id(("check-entry", start + index))
                                    .w(px(room))
                                    .h(px(35.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(LIFTED_HEX)))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        // Row click toggles when a bulk
                                        // selection is underway, else picks.
                                        if eligible && !this.selection.is_empty() {
                                            this.selection.toggle(&inspect_path);
                                            this.note = None;
                                            cx.notify();
                                            return;
                                        }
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
                                            this.inspect_armed = false;
                                            this.note = None;
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        div()
                                            .w(px(room - 83.0))
                                            .flex()
                                            .flex_col()
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(bone(0.96))
                                                    .child(fit_measured(
                                                        crate::fonts::Face::SansMedium,
                                                        title,
                                                        12.5,
                                                        (room - 84.0) as f64,
                                                        FitCut::Middle,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_size(px(11.0))
                                                    .text_color(bone(0.64))
                                                    .child(fit_measured(
                                                        crate::fonts::Face::Sans,
                                                        &verdict.unwrap_or_else(|| {
                                                            format!(
                                                                "{}  ·  {}",
                                                                kind_label,
                                                                age_text(
                                                                    now.saturating_sub(*newest)
                                                                        / 86_400
                                                                )
                                                            )
                                                        }),
                                                        11.0,
                                                        (room - 84.0) as f64,
                                                        FitCut::Middle,
                                                    )),
                                            ),
                                    )
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .text_size(px(12.5))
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
                .gap(px(1.0))
                .children(self.note.clone().map(|note| {
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.8))
                        .child(note)
                        .into_any_element()
                }))
                .children(
                    (paint_mode == MaterialMode::ThreeD && !self.filter.trees).then(|| {
                        button("largest-files", "Largest files".to_string(), false)
                            .w(px(inner_w))
                            .h(px(24.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.show_largest_files = true;
                                cx.notify();
                            }))
                            .into_any_element()
                    }),
                )
                .children((!matched_rows.is_empty() && !self.filter.trees).then(|| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(28.0))
                        .children(if self.selection.is_empty() {
                            vec![
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(bone(0.8))
                                    .child(if cfg!(windows) {
                                        "Select a folder to review in File Explorer"
                                    } else {
                                        "Check folders for bulk cleanup"
                                    })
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
                                    .w(px(48.0))
                                    .h(px(26.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.selection.clear();
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                                button("bulk-review", "Review".to_string(), true)
                                    .w(px(70.0))
                                    .h(px(26.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.review_selection();
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                            ]
                        })
                        .into_any_element()
                }))
                .children((!matched_rows.is_empty()).then(|| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .h(px(32.0))
                        .child(
                            button(
                                "cleanup-sort",
                                if matches!(self.sort, SortOrder::Oldest) {
                                    "Oldest first ↓".to_string()
                                } else {
                                    "Largest first ↓".to_string()
                                },
                                false,
                            )
                            .w(px(102.0))
                            .h(px(25.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.sort = this.sort.toggle();
                                this.page = 0;
                                cx.notify();
                            })),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(bone(0.65))
                                .child(format!(
                                    "{}–{} of {}",
                                    start + 1,
                                    end,
                                    count_text(matched_rows.len() as u64)
                                )),
                        )
                        .children((page > 0).then(|| {
                            button("check-prev", "‹".to_string(), false)
                                .w(px(26.0))
                                .h(px(25.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.page = this.page.saturating_sub(1);
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .children((end < matched_rows.len()).then(|| {
                            button("check-next", "›".to_string(), false)
                                .w(px(26.0))
                                .h(px(25.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.page += 1;
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .into_any_element()
                }))
                .children(rows)
                .into_any_element()
        };

        // Category rows: animated liquid bar = share of the
        // largest kind (upstream bars), stir on hover, no
        // invented skin strip/leading edge.
        let mut kinds: Vec<(Kind, u64, u64)> = KINDS
            .iter()
            .map(|kind| (*kind, sums[kind.index()].0, sums[kind.index()].1))
            .filter(|(kind, bytes, _)| *bytes > 0 || self.filter.kind_selected(*kind))
            .collect();
        kinds.sort_by_key(|(_, bytes, _)| std::cmp::Reverse(*bytes));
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
                let share = self.bar_share[kind.index()].clamp(0.0, 1.0);
                let stir = self.bar_stir[kind.index()].clamp(0.0, 1.0);
                let bar_w = inner_w * share;
                // Stir brightens the bar surface (shader approx).
                let glow = 0.10 + 0.35 * stir;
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
                    .on_mouse_move(cx.listener(move |this, _event, _window, cx| {
                        if this.bar_stir[kind.index()] < 0.9 {
                            this.bar_stir[kind.index()] = 1.0;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if this.filter.trees || this.scanning {
                            return;
                        }
                        this.bar_stir[kind.index()] = 1.0;
                        this.filter.toggle_kind(kind);
                        this.filter_changed();
                        cx.notify();
                    }))
                    .child(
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
                                    .h(px(29.0))
                                    .w(px(bar_w))
                                    .bg(gradient(
                                        with_alpha(rgb(0xff8a7a).into(), glow * dim),
                                        with_alpha(rgb(0xff8a7a).into(), 0.0),
                                    )),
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
        let kind_room = kind_room_for(
            height,
            paint_mode == MaterialMode::ThreeD,
            self.inspect.is_some(),
            sidebar_page,
        );
        let categories_overflow = kinds.len() > kind_room;

        let share = if scope_bytes > 0 {
            (self.shown_total / scope_bytes as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let whole = self.root_path.parent().is_none()
            || (cfg!(target_os = "macos") && self.root_path == Path::new("/"));
        let (keep_w, red_w) = tube_widths(
            whole,
            self.space.total,
            self.space.free,
            root_bytes as f64,
            self.shown_total,
            self.scanning,
            cfg!(windows),
            inner_w,
        );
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
        let tube_caption = fit_measured(
            crate::fonts::Face::Sans,
            &if whole && self.space.total > 0 {
                format!(
                    "{} free of {}",
                    size_text(self.space.free),
                    size_text(self.space.total)
                )
            } else {
                format!("{} in {}", size_text(root_bytes), root_name)
            },
            12.5,
            inner_w as f64,
            FitCut::Middle,
        );
        let drop_w = if height < 720.0 { 69.0 } else { 88.0 };

        let (scan_category_rows, category_rows) = if self.scanning {
            (category_rows, Vec::new())
        } else {
            (Vec::new(), category_rows)
        };
        // Panel: manual selection / review replaces the whole
        // panel (upstream bulk_review); else summary + tube +
        // source + ranges + categories/tree + bottom.
        let panel: AnyElement = if reviewing || !self.manual.is_empty() {
            let manual_mode = !self.manual.is_empty();
            let items: Vec<(String, PathBuf, u64)> = if manual_mode {
                self.manual
                    .iter()
                    .map(|item| {
                        (
                            item.path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| display_path(&item.path)),
                            item.path.clone(),
                            item.bytes,
                        )
                    })
                    .collect()
            } else {
                disk.as_ref()
                    .map(|disk| {
                        self.selection
                            .selected_items(&disk.items)
                            .iter()
                            .map(|item| {
                                (
                                    item.path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| display_path(&item.path)),
                                    item.path.clone(),
                                    item.bytes,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let count = items.len();
            let total: u64 = items.iter().map(|item| item.2).sum();
            let label = review_label(manual_mode, count);
            let rows: Vec<AnyElement> = items
                .into_iter()
                .enumerate()
                .map(|(index, (name, path, bytes))| {
                    let remove_path = path.clone();
                    div()
                        .id(("review-row", index))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .pb(px(14.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            // Click a row to remove it (selection
                            // screen only; review is locked).
                            if this.view != View::Review {
                                this.manual.retain(|item| item.path != remove_path);
                                this.note = None;
                                cx.notify();
                            }
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(fit_measured(
                                            crate::fonts::Face::SansSemiBold,
                                            &name,
                                            13.0,
                                            (inner_w - 90.0) as f64,
                                            FitCut::Middle,
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(bone(0.82))
                                        .child(size_text(bytes)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(bone(0.70))
                                .child(display_path(&path)),
                        )
                        .into_any_element()
                })
                .collect();
            let ready = !self.busy && !self.scanning && count > 0;
            div()
                .w(px(SIDEBAR_W))
                .flex()
                .flex_col()
                .px(px(22.0))
                .py(px(18.0))
                .child(
                    div()
                        .text_size(px(21.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(if reviewing {
                            "Review cleanup"
                        } else {
                            "Selection"
                        }),
                )
                .child(div().h(px(6.0)))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.84))
                        .child(format!("{label}  ·  {}", size_text(total))),
                )
                .child(div().h(px(14.0)))
                .child(
                    div()
                        .id("review-scroll")
                        .flex_1()
                        .overflow_y_scroll()
                        .children(rows),
                )
                .child(div().h(px(12.0)))
                .children((!reviewing).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(bone(0.84))
                                .child(self.note.clone().unwrap_or_else(|| {
                                    if cfg!(target_os = "macos") {
                                        "⌘-click to change the selection. A folder includes all its contents."
                                            .to_string()
                                    } else {
                                        "Ctrl-click to change the selection. A folder includes all its contents."
                                            .to_string()
                                    }
                                })),
                        )
                        .child(div().h(px(8.0)))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .children(ready.then(|| {
                                    button("review-items", "Review".to_string(), true)
                                        .w(px(104.0))
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.review_selection();
                                            cx.notify();
                                        }))
                                        .into_any_element()
                                }))
                                .child(div().flex_1())
                                .child(
                                    button("selection-clear", "Clear".to_string(), false)
                                        .w(px(70.0))
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.manual.clear();
                                            this.selection.clear();
                                            this.note = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .into_any_element()
                }))
                .children((reviewing && self.busy).then(|| {
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(bone(0.9))
                        .child(format!("Moving to Trash · {count} left"))
                        .into_any_element()
                }))
                .children((reviewing && !self.busy).then(|| {
                    let back_w = if manual_mode { 104.0 } else { 70.0 };
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(bone(0.8))
                                .child("Check all paths. Folders include all contents."),
                        )
                        .child(div().h(px(8.0)))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .child(
                                    button("review-back", "Back".to_string(), false)
                                        .w(px(back_w))
                                        .h(px(34.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _event, _window, cx| {
                                            this.view = View::Map;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    red_button(
                                        "review-trash",
                                        format!("Move {label} to Trash"),
                                        false,
                                    )
                                    .w(px(inner_w - back_w - 8.0))
                                    .h(px(34.0))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.move_review(cx);
                                    })),
                                ),
                        )
                        .into_any_element()
                }))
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
                                .w(px(inner_w - drop_w))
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
                                        .text_size(px(if self.shown_total >= 1.0e11 {
                                            36.0
                                        } else {
                                            41.0
                                        }))
                                        .child(size_text(self.shown_total.max(0.0) as u64)),
                                )
                                .children(cfg!(windows).then(|| {
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(bone(0.72))
                                        .child("Logical size · not space freed")
                                })),
                        )
                        .child(
                            div().w(px(drop_w)).h(px(drop_w * 1.145)).child(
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
                .child(div().h(px(8.0)))
                .child(
                    div()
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
                .child(div().h(px(7.0)))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(bone(0.62))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(tube_caption),
                )
                .child(div().h(px(14.0)))
                .children(self.scanning.then(|| {
                    // Scanning: kinds only, scrollable (upstream).
                    div()
                        .id("scan-kinds")
                        .flex_1()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .children(scan_category_rows)
                        .into_any_element()
                }))
                .children((!self.scanning).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(5.0))
                                .h(px(28.0))
                                .child(
                                    button(
                                        "source-cleanup",
                                        "Cleanup".to_string(),
                                        !self.filter.trees,
                                    )
                                    .w(px((inner_w - 5.0) * 0.5))
                                    .h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if this.filter.trees && !this.busy {
                                            this.filter.trees = false;
                                            this.filter.categories = 0;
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
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if !this.filter.trees && !this.busy {
                                            this.filter.trees = true;
                                            this.filter.categories = 0;
                                            this.filter_changed();
                                            cx.notify();
                                        }
                                    })),
                                ),
                        )
                        .child(div().h(px(10.0)))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(bone(0.82))
                                .child("Minimum size"),
                        )
                        .child(segmented(cx, "size", &SIZE_LABELS, self.filter.size_idx, true))
                        .child(
                            div()
                                .mt(px(10.0))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(bone(0.82))
                                .child("Unchanged for at least"),
                        )
                        .child(segmented(cx, "age", &AGE_LABELS, self.filter.age_idx, false))
                        .children(self.filter.trees.then(|| {
                            // Tree panel (upstream tree_panel).
                            let picked_tree = self.inspect.as_ref().and_then(|inspect| {
                                disk.as_ref().and_then(|disk| {
                                    disk.items.iter().find(|item| {
                                        item.path == inspect.path && item.kind == Kind::Tree
                                    })
                                })
                            });
                            let line = |text: String, size: f32, weight: FontWeight, alpha: f32| {
                                div()
                                    .text_size(px(size))
                                    .font_weight(weight)
                                    .text_color(bone(alpha))
                                    .child(text)
                                    .into_any_element()
                            };
                            let mut col = div().flex().flex_col().gap(px(4.0));
                            match picked_tree {
                                None => {
                                    col = col
                                        .child(line(
                                            if matched_count == 0 {
                                                "No linked worktrees here".to_string()
                                            } else {
                                                "Select a worktree to check its branch."
                                                    .to_string()
                                            },
                                            12.5,
                                            FontWeight::MEDIUM,
                                            0.78,
                                        ))
                                        .child(line(
                                            "Sizes include source files and caches."
                                                .to_string(),
                                            12.5,
                                            FontWeight::MEDIUM,
                                            0.78,
                                        ));
                                }
                                Some(item) => {
                                    let path = item.path.clone();
                                    if self.checking {
                                        col = col.child(line(
                                            "Checking worktree…".to_string(),
                                            12.5,
                                            FontWeight::MEDIUM,
                                            0.78,
                                        ));
                                    } else if let Some((reviewed, review)) = &self.review
                                        && *reviewed == path
                                    {
                                        col = col
                                            .child(line(
                                                review.verdict.clone(),
                                                14.0,
                                                FontWeight::SEMIBOLD,
                                                1.0,
                                            ))
                                            .child(line(
                                                fit_measured(
                                                    crate::fonts::Face::SansMedium,
                                                    &review.branch,
                                                    12.5,
                                                    inner_w as f64,
                                                    FitCut::Middle,
                                                ),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ))
                                            .child(line(
                                                review.local.clone(),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ))
                                            .child(line(
                                                review.remote.clone(),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ))
                                            .child(line(
                                                review.pr.clone(),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ));
                                    } else {
                                        col = col
                                            .child(line(
                                                "Check only repositories you trust."
                                                    .to_string(),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ))
                                            .child(line(
                                                "GitHub uses gh to look up this commit."
                                                    .to_string(),
                                                12.5,
                                                FontWeight::MEDIUM,
                                                0.78,
                                            ));
                                    }
                                    if !self.busy {
                                        let check_a = path.clone();
                                        let check_b = path.clone();
                                        col = col.child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .gap(px(6.0))
                                                .h(px(27.0))
                                                .child(
                                                    button(
                                                        "check-local",
                                                        "Check local Git".to_string(),
                                                        false,
                                                    )
                                                    .w(px(130.0))
                                                    .h(px(27.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(
                                                        move |this, _event, _window, cx| {
                                                            this.check_worktree(
                                                                check_a.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    button(
                                                        "check-github",
                                                        "Check Git + GitHub PR".to_string(),
                                                        false,
                                                    )
                                                    .w(px(inner_w - 136.0))
                                                    .h(px(27.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(
                                                        move |this, _event, _window, cx| {
                                                            this.check_worktree(
                                                                check_b.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                ),
                                        );
                                    }
                                }
                            }
                            col.into_any_element()
                        }))
                        .children((!self.filter.trees).then(|| {
                            div()
                                .mt(px(10.0))
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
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
                                                .text_size(px(11.5))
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
                                        .gap(px(4.0))
                                        .when(categories_overflow, |style| {
                                            style
                                                .h(px(kind_room as f32 * 33.0 - 4.0))
                                                .overflow_y_scroll()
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
                                        .text_size(px(11.5))
                                        .text_color(bone(0.64))
                                        .child(format!(
                                            "Scroll for all {} categories",
                                            kinds.len()
                                        ))
                                }))
                                .into_any_element()
                        }))
                        .into_any_element()
                }))
                .child(div().flex_1())
                .children((!self.scanning).then_some(bottom))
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
            .child(map_element)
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
            .child(panel)
            .children(self.menu.clone().map(|(x, y, path, is_dir)| {
                // Edge-clamped menu: Go / Reveal / Copy Path /
                // Review (E17).
                let menu_w = 200.0;
                let menu_h = if is_dir { 148.0 } else { 112.0 };
                let x = x.min((width - menu_w - 8.0).max(8.0)).max(8.0);
                let y = y.min((height - menu_h - 8.0).max(8.0)).max(8.0);
                let go = path.clone();
                let reveal = path.clone();
                let copy = path.clone();
                let review = path.clone();
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(menu_w))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(px(8.0))
                    .bg(rgb(SOLID_HEX))
                    .border_1()
                    .border_color(rgb(TUBE_BORDER_HEX))
                    .children(is_dir.then(|| {
                        button("menu-go", "Go".to_string(), false)
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.menu = None;
                                this.enter_path(&go);
                                cx.notify();
                            }))
                            .into_any_element()
                    }))
                    .child(
                        button("menu-reveal", "Reveal".to_string(), false)
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.menu = None;
                                let path = reveal.clone();
                                std::thread::spawn(move || {
                                    crate::platform::reveal_path(&path);
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        button("menu-copy", "Copy Path".to_string(), false)
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.menu = None;
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    crate::platform::usual_path(&copy)
                                        .to_string_lossy()
                                        .into_owned(),
                                ));
                                cx.notify();
                            })),
                    )
                    .child(
                        button("menu-review", "Review".to_string(), false)
                            .h(px(28.0))
                            .flex()
                            .items_center()
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.menu = None;
                                // Review this path: manual row if
                                // eligible, else bulk selection.
                                if let Ok(item) = this.manual_item_for_path(&review) {
                                    if !this
                                        .manual
                                        .iter()
                                        .any(|existing| existing.path == review)
                                        && !manual_selection_conflicts(&this.manual, &review)
                                    {
                                        this.manual.push(item);
                                    }
                                    this.inspect = None;
                                    this.view = View::Review;
                                } else if let Some(disk) = &this.disk
                                    && disk.items.iter().any(|item| {
                                        item.path == review
                                            && can_trash(item, &disk.root.path)
                                    })
                                {
                                    this.selection.clear();
                                    this.selection.toggle(&review);
                                    this.manual.clear();
                                    this.inspect = None;
                                    this.view = View::Review;
                                } else {
                                    this.note = Some(
                                        "Protected item or outside your home folder."
                                            .to_string(),
                                    );
                                }
                                cx.notify();
                            })),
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
                    if this.scanning {
                        return;
                    }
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



/// Rounded-rectangle outline points (for rims/halos: GPUI quads
/// fill rounded but stroke paths are sharp-cornered).
fn rounded_rect_points(rect: Rect, radius: f64) -> Vec<MatPoint> {
    let r = radius.min(rect.w / 2.0).min(rect.h / 2.0).max(0.0);
    let corners = [
        (rect.x + rect.w - r, rect.y + r, -90.0f64),
        (rect.x + rect.w - r, rect.y + rect.h - r, 0.0),
        (rect.x + r, rect.y + rect.h - r, 90.0),
        (rect.x + r, rect.y + r, 180.0),
    ];
    let mut points = Vec::new();
    for (cx, cy, start) in corners {
        for step in 0..=4 {
            let angle = (start + step as f64 * 22.5).to_radians();
            points.push(MatPoint::new(cx + r * angle.cos(), cy + r * angle.sin()));
        }
    }
    points
}

fn ellipse_points(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<MatPoint> {
    (0..24)
        .map(|step| {
            let angle = step as f64 / 24.0 * std::f64::consts::TAU;
            MatPoint::new(cx + rx * angle.cos(), cy + ry * angle.sin())
        })
        .collect()
}

/// X range of a closed outline at height `y` (scanline clip).
fn outline_x_range(outline: &[MatPoint], y: f64) -> Option<(f64, f64)> {
    let mut lo = f64::MAX;
    let mut hi = f64::MIN;
    for pair in outline.windows(2).chain(std::iter::once(
        [outline[outline.len() - 1], outline[0]].as_slice(),
    )) {
        let (a, b) = (pair[0], pair[1]);
        if (a.y - y) * (b.y - y) <= 0.0 && (a.y - b.y).abs() > 1e-9 {
            let t = (y - a.y) / (b.y - a.y);
            let x = a.x + (b.x - a.x) * t;
            lo = lo.min(x);
            hi = hi.max(x);
        }
    }
    (lo <= hi).then_some((lo, hi))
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
        // Dark glass body, then liquid clipped to the silhouette
        // in horizontal strips under a wavy surface (E3).
        paint_polygon(
            window,
            origin,
            &outline,
            gradient(rgb(0x2a0d12).into(), rgb(0x170609).into()),
        );
        if fill_level > 0.001 {
            let surface_y = height * (1.0 - fill_level);
            let strip = (height / 48.0).max(1.0);
            let mut y = surface_y;
            while y < height {
                let y1 = (y + strip).min(height);
                if let Some((lo, hi)) = outline_x_range(&outline, (y + y1) / 2.0) {
                    let depth = ((y - surface_y) / height.max(1.0)).clamp(0.0, 1.0);
                    let top = hsla_of(liquid_color((depth * 90.0) as f32, 120.0), 1.0);
                    let bottom =
                        hsla_of(liquid_color(((depth + 0.05) * 90.0) as f32, 120.0), 1.0);
                    // Wavy top edge only on the first strip.
                    if (y - surface_y).abs() < 0.01 {
                        let steps = 24usize;
                        let mut points: Vec<MatPoint> = (0..=steps)
                            .map(|step| {
                                let x = lo + (hi - lo) * step as f64 / steps as f64;
                                let wave =
                                    (x * 0.11).sin() * height * 0.018
                                        + (x * 0.23).cos() * height * 0.010;
                                MatPoint::new(x, clamp_range(y + wave, 0.0, height))
                            })
                            .collect();
                        points.push(MatPoint::new(hi, y1));
                        points.push(MatPoint::new(lo, y1));
                        paint_polygon(window, origin, &points, gradient(top, bottom));
                    } else {
                        paint_polygon(
                            window,
                            origin,
                            &[
                                MatPoint::new(lo, y),
                                MatPoint::new(hi, y),
                                MatPoint::new(hi, y1),
                                MatPoint::new(lo, y1),
                            ],
                            gradient(top, bottom),
                        );
                    }
                }
                y = y1;
            }
        }
    } else {
        paint_polygon(
            window,
            origin,
            &outline,
            gradient(rgb(0xe01731).into(), rgb(0x5a0412).into()),
        );
    }
    // Marble veins, clipped by construction to the inner box.
    for (seed, alpha) in [(7u64, 0.20f32), (19, 0.13), (31, 0.09)] {
        let line = vein_polyline(seed, width * 0.62, height * 0.52, 0);
        let points: Vec<MatPoint> = line
            .into_iter()
            .map(|point| MatPoint::new(width * 0.19 + point.x, height * 0.38 + point.y))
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
    // Gloss: soft upper-left highlight, height-responsive.
    if width >= 24.0 {
        let gloss = ellipse_points(
            width * 0.36,
            height * 0.34,
            width * 0.13,
            height * 0.20,
        );
        paint_polygon(
            window,
            origin,
            &gloss,
            gradient(
                with_alpha(rgb(0xffffff).into(), 0.20),
                with_alpha(rgb(0xffffff).into(), 0.0),
            ),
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
    let count = ((area / 5200.0) as usize).clamp(5, 18);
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
        let width = 0.7 + crest * 1.9 + if lit { 0.8 } else { 0.0 };
        // Contour bands: faint offset echoes either side of the
        // crest line, like the shader's marble contour rings.
        for offset in [-3.5f64, 3.5] {
            let echo: Vec<MatPoint> = points
                .iter()
                .map(|point| MatPoint::new(point.x + offset, point.y + offset * 0.6))
                .collect();
            paint_polyline(
                window,
                origin,
                &echo,
                (width * 0.6).max(0.5),
                with_alpha(
                    rgb(BONE_HEX).into(),
                    alpha * strength * 0.16 * (0.25 + 0.75 * crest),
                ),
                false,
            );
        }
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
    if !tile.is_group && !tile.is_rest && tile.rect.w > 174.0 && tile.rect.h > 111.0 && tile.is_item {
        let big = tile.rect.w > 260.0 && tile.rect.h > 150.0;
        let number = if big { 36.0 } else { 24.0 };
        let base = tile.rect.y + tile.rect.h - if big { 100.0 } else { 85.0 };
        let room = tile.rect.w - 28.0;
        paint_text_styled(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 14.0), px(base as f32)),
            &fit_measured(
                crate::fonts::Face::SansSemiBold,
                &tile.hero_title,
                14.0,
                room,
                FitCut::Middle,
            ),
            14.0,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha),
            false,
            true,
        );
        paint_text_weighted(
            window,
            cx,
            origin + point(px(tile.rect.x as f32 + 14.0), px(base as f32 + 20.0)),
            &fit_measured(
                crate::fonts::Face::SansMedium,
                &tile.hero_detail,
                12.0,
                room,
                FitCut::Middle,
            ),
            12.0,
            with_alpha(rgb(BONE_HEX).into(), 0.80 * tile.alpha),
            false,
            FontWeight::MEDIUM,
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
    if tile.rect.w <= 46.0 || tile.rect.h <= 22.0 {
        return;
    }
    // Upstream label(): size by depth/room, measured fit, REST
    // dimmed and suppressed when truncated, size side/below.
    let outer = tile.depth == 0;
    let size = if outer {
        12.5
    } else if !tile.is_group && tile.rect.w > 140.0 && tile.rect.h > 80.0 {
        13.0
    } else {
        11.0
    };
    let left = tile.rect.x
        + if tile.is_group {
            if outer { 9.0 } else { 6.0 }
        } else {
            7.0
        };
    let top = tile.rect.y
        + if tile.is_group {
            if outer { 6.0 } else { 3.5 }
        } else if tile.level > 0.5 {
            air_gap(tile.rect.h) + 6.0
        } else {
            5.0
        };
    let bytes = size_text(tile.bytes);
    let small = if size > 12.0 { 11.5 } else { 10.0 };
    let wide = crate::fonts::measure(crate::fonts::Face::Sans, &bytes, small);
    let room = tile.rect.x + tile.rect.w - left - 7.0;
    let side = tile.is_group && room > wide + 60.0;
    let name = if tile.is_rest {
        tile.label.clone()
    } else {
        tile.label.clone()
    };
    let face = if tile.is_group {
        crate::fonts::Face::SansSemiBold
    } else {
        crate::fonts::Face::SansMedium
    };
    let text = fit_measured(
        face,
        &name,
        size,
        if side { room - wide - 10.0 } else { room },
        FitCut::Middle,
    );
    if text.is_empty() || (tile.is_rest && text != name) {
        return;
    }
    let bright = if tile.is_rest {
        0.38
    } else if tile.is_group {
        if outer { 0.92 } else { 0.62 }
    } else {
        1.0
    };
    let line = size * 1.35;
    paint_text_weighted(
        window,
        cx,
        origin + point(px(left as f32), px(top as f32)),
        &text,
        size,
        with_alpha(rgb(BONE_HEX).into(), tile.alpha * bright),
        false,
        if tile.is_group {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        },
    );
    if side {
        paint_text(
            window,
            cx,
            origin
                + point(
                    px((tile.rect.x + tile.rect.w - 8.0 - wide) as f32),
                    px(top as f32 + 0.5),
                ),
            &bytes,
            small as f32,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha * bright * 0.62),
        );
    } else if !tile.is_group && top + 2.0 * line < tile.rect.y + tile.rect.h && room > wide {
        paint_text(
            window,
            cx,
            origin + point(px(left as f32), px((top + line) as f32)),
            &bytes,
            small as f32,
            with_alpha(rgb(BONE_HEX).into(), tile.alpha * bright * 0.91),
        );
    }
}

/// A folder frame: near-black body, rounded rim, head label via
/// the shared label rules. Children paint over afterwards.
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
        &rounded_rect_points(tile.rect, 11.0),
        1.0,
        with_alpha(rgb(BONE_HEX).into(), 0.14 * tile.alpha),
        true,
    );
    if tile.head_height > 0.0 {
        paint_label(tile, origin, window, cx);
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
    // Dark marble clouds: layered translucent ellipses seeded
    // per tile (shader pool approximation), kept inside the rim.
    if rect.w > 70.0 && rect.h > 50.0 {
        let mut state = seed ^ 0x9e3779b97f4a7c15;
        for layer in 0..5 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let fx = ((state >> 33) % 60) as f64 / 100.0 + 0.2;
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let fy = ((state >> 33) % 55) as f64 / 100.0 + 0.22;
            let cloud = ellipse_points(
                rect.x + rect.w * fx,
                rect.y + rect.h * fy,
                rect.w * (0.16 + layer as f64 * 0.035),
                rect.h * (0.12 + layer as f64 * 0.03),
            );
            paint_polygon(
                window,
                origin,
                &cloud,
                gradient(
                    with_alpha(rgb(0x120406).into(), 0.16 * tile.alpha),
                    with_alpha(rgb(0x120406).into(), 0.0),
                ),
            );
        }
    }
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
        // Inner glow rim, rounded (no peach top band).
        paint_polyline(
            window,
            origin,
            &rounded_rect_points(rect, 9.0),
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
            &rounded_rect_points(rect, 9.0),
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
    hint: Option<&str>,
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
                for index in 0..7 {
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
                &fit_measured(crate::fonts::Face::SansSemiBold, root_name, 14.0, 104.0, FitCut::Middle),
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
        // Label chips (upstream cutaway): roof ≥66×24, width
        // rules, tall 43 / short 22, REST reads "Small files".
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
            if roof_w < 66.0 || roof_h < 24.0 {
                continue;
            }
            let center = MatPoint::new(
                faces.roof.iter().map(|p| p.x).sum::<f64>() / 4.0,
                faces.roof.iter().map(|p| p.y).sum::<f64>() / 4.0,
            );
            let wide = tile.branch && roof_w > 215.0;
            let chip_w = (if wide {
                roof_w * 0.5 - 24.0
            } else {
                roof_w - 12.0
            })
            .min(155.0)
            .max(40.0);
            let tall = roof_h > 49.0;
            let chip_h = if tall { 43.0 } else { 22.0 };
            let chip = Rect::new(
                center.x - chip_w / 2.0,
                center.y - chip_h / 2.0,
                chip_w,
                chip_h,
            );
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
            let name = if tile.is_rest {
                "Small files".to_string()
            } else {
                tile.label.clone()
            };
            paint_text_styled(
                window,
                cx,
                origin + point(px(chip.x as f32 + 7.0), px(chip.y as f32 + 3.0)),
                &fit_measured(
                    crate::fonts::Face::SansSemiBold,
                    &name,
                    if tall { 14.0 } else { 11.0 },
                    chip_w - 14.0,
                    FitCut::Middle,
                ),
                if tall { 14.0 } else { 11.0 },
                with_alpha(rgb(BONE_HEX).into(), tile.alpha),
                false,
                true,
            );
            if tall {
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
    if let Some(hint) = hint {
        let width = crate::fonts::measure(crate::fonts::Face::SansSemiBold, hint, 11.5);
        paint_text_styled(
            window,
            cx,
            origin
                + point(
                    px((map.w / 2.0 - width / 2.0) as f32),
                    px((map.h - 18.0) as f32),
                ),
            hint,
            11.5,
            rgb(0xcaa7ac).into(),
            false,
            true,
        );
    }
}
fn paint_tiles(
    tiles: &[Tile],
    roots: &[(String, u64)],
    clock: f64,
    mode: MaterialMode,
    picked: Option<&Path>,
    flow_hint: Option<&str>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let origin: Point<Pixels> = bounds.origin;
    if mode == MaterialMode::ThreeD {
        paint_tiles_3d(tiles, roots, clock, flow_hint, bounds, window, cx);
        return;
    }
    // Halo pass: multi-ring additive glow to 34pt under wet
    // tiles (level ≥0.12, area ≥700), strength per upstream;
    // picked tile gets a white halo at 0.6.
    for tile in tiles {
        if tile.is_group || tile.level < 0.12 || tile.rect.w * tile.rect.h < 700.0 {
            continue;
        }
        let strength = halo_strength(
            tile.alpha as f64,
            tile.seen,
            tile.level,
            tile.rect.w,
            tile.rect.h,
        ) as f32;
        for (reach, fraction) in [(34.0, 0.10f32), (24.0, 0.18), (15.0, 0.30), (8.0, 0.45)] {
            let halo = Rect::new(
                tile.rect.x - reach,
                tile.rect.y - reach,
                tile.rect.w + reach * 2.0,
                tile.rect.h + reach * 2.0,
            );
            window.paint_quad(
                fill(
                    bounds_of(origin, halo, 0.0),
                    with_alpha(rgb(FRESH_HEX).into(), strength * fraction),
                )
                .corner_radii(px((9.0 + reach) as f32)),
            );
        }
    }
    if let Some(picked) = picked {
        for tile in tiles.iter().filter(|tile| tile.path() == Some(picked)) {
            for (reach, fraction) in [(34.0, 0.08f32), (20.0, 0.16), (10.0, 0.28)] {
                let halo = Rect::new(
                    tile.rect.x - reach,
                    tile.rect.y - reach,
                    tile.rect.w + reach * 2.0,
                    tile.rect.h + reach * 2.0,
                );
                window.paint_quad(
                    fill(
                        bounds_of(origin, halo, 0.0),
                        with_alpha(rgb(0xffffff).into(), 0.6 * fraction * tile.alpha),
                    )
                    .corner_radii(px((9.0 + reach) as f32)),
                );
            }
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
                &rounded_rect_points(band, 8.0),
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
                    titlebar: Some(TitlebarOptions {
                        title: Some("Leech".into()),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(900.0), px(640.0))),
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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_size_matches_upstream_formula() {
        assert_eq!(page_size_for(640.0), 3);
        assert_eq!(page_size_for(900.0), 7);
        assert_eq!(page_size_for(720.0), 5);
        assert_eq!(page_size_for(2000.0), 7);
    }

    #[test]
    fn kind_room_matches_upstream_formula() {
        // h=900, flat, no card, page 7: (900-431-290)/33 = 5
        assert_eq!(kind_room_for(900.0, false, false, 7), 5);
        // picked card reserves 210: (900-431-210)/33 = 7
        assert_eq!(kind_room_for(900.0, false, true, 7), 7);
        assert_eq!(kind_room_for(640.0, true, false, 3), 1);
    }

    #[test]
    fn tube_widths_volume_and_windows_capacity() {
        // Whole volume: keep = used-bad, red = shown share.
        let (keep, red) = tube_widths(true, 1000, 400, 600.0, 100.0, false, false, 296.0);
        assert!((keep - 148.0).abs() < 0.01);
        assert!((red - 29.6).abs() < 0.01);
        // Windows whole volume: capacity only, no red.
        let (keep, red) = tube_widths(true, 1000, 400, 600.0, 100.0, false, true, 296.0);
        assert!((keep - 177.6).abs() < 0.01);
        assert_eq!(red, 0.0);
        // Folder root: denominator is the folder itself.
        let (keep, red) = tube_widths(false, 0, 0, 200.0, 50.0, false, false, 296.0);
        assert!((keep - 222.0).abs() < 0.01);
        assert!((red - 74.0).abs() < 0.01);
    }

    #[test]
    fn review_label_nouns() {
        assert_eq!(review_label(true, 1), "1 item");
        assert_eq!(review_label(true, 3), "3 items");
        assert_eq!(review_label(false, 1), "1 folder");
        assert_eq!(review_label(false, 2), "2 folders");
    }

    #[test]
    fn fit_measured_keeps_path_end() {
        let fitted = fit_measured(
            crate::fonts::Face::Sans,
            "~/dev/some/long/project/node_modules",
            12.0,
            90.0,
            FitCut::Front,
        );
        assert!(fitted.starts_with('…'));
        assert!(fitted.ends_with("node_modules"));
        assert!(
            crate::fonts::measure(crate::fonts::Face::Sans, &fitted, 12.0) <= 90.0
        );
        assert_eq!(
            fit_measured(crate::fonts::Face::Sans, "short", 12.0, 90.0, FitCut::Middle),
            "short"
        );
    }
}
