//! GPUI window: header, search/filters toolbar, treemap canvas,
//! inspector sidebar, cleanup list and review. All scan, classify,
//! filter and selection logic lives in `crate::engine`; desktop
//! actions in `crate::platform`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, Div, ElementId, FocusHandle, Hsla,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, QuitMode, Render,
    SharedString, Stateful, TextAlign, TextRun, Window, WindowBounds, WindowOptions, canvas, div,
    fill, point, px, rgb, size,
};

use crate::engine::classify::{KINDS, Kind};
use crate::engine::cleanup::{Selection, SortOrder, page_count, page_slice, sort_items};
use crate::engine::filter::{AGE_LABELS, Filter, SIZE_LABELS};
use crate::engine::format::{age_text, count_text, size_text};
use crate::engine::inspect::{Inspect, inspect_file, inspect_item, inspect_node, item_title};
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
    target: TileTarget,
    hover: String,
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

    /// Ancestor chain root-first down to the folder being shown,
    /// for manual-selection eligibility.
    fn ancestor_chain<'a>(&self, disk: &'a Disk) -> Vec<&'a Node> {
        let mut chain = vec![&disk.root];
        let mut node = &disk.root;
        for path in &self.stack {
            match node.children.iter().find(|child| &child.path == path) {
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
        let ancestors = self.ancestor_chain(&disk);
        let focus = ancestors
            .last()
            .map(|node| node.path.clone())
            .unwrap_or_else(|| disk.root.path.clone());
        let home =
            crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("/nonexistent-home"));
        let current = self.current(&disk);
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
            TileTarget::File(_, _, _, _) => current
                .loose
                .iter()
                .find(|file| file.path == path)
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

    fn build_tiles(&mut self, area: Rect) {
        self.tiles.clear();
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let node = self.current(&disk);
        let scope = node.path.clone();
        let now = now_secs();
        let matched_only = self.matches_only && self.filter.active();
        let mut entries: Vec<(String, u64, Hsla, TileTarget, String)> = Vec::new();
        for child in &node.children {
            let matched = self
                .filter
                .matched_bytes_under(&disk.items, &scope, &child.path, now);
            let weight = if matched_only { matched } else { child.bytes };
            if weight == 0 {
                continue;
            }
            let mut color = folder_color(child.category);
            if self.filter.active() && !matched_only && matched == 0 {
                color.a = 0.3;
            }
            entries.push((
                child.name.clone(),
                weight,
                color,
                TileTarget::Dir(child.path.clone()),
                format!("{}  ·  {}", child.path.display(), size_text(child.bytes)),
            ));
        }
        if !matched_only {
            for file in &node.loose {
                if file.bytes == 0 {
                    continue;
                }
                let mut color = file_color(&file.name);
                if self.filter.active() {
                    color.a = 0.3;
                }
                entries.push((
                    file.name.clone(),
                    file.bytes,
                    color,
                    TileTarget::File(
                        file.name.clone(),
                        file.path.clone(),
                        file.bytes,
                        file.modified,
                    ),
                    format!("{}  ·  {}", file.path.display(), size_text(file.bytes)),
                ));
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        // Upstream cell inclusion: at most 160 parts, each at least
        // MIN_AREA square points; the remainder is one "small files" cell.
        let total: u64 = entries.iter().map(|e| e.1).sum();
        let area_pt = (area.w * area.h).max(1.0);
        let min_bytes = (total as f64 * MIN_TILE_AREA / area_pt) as u64 + 1;
        let mut kept: Vec<(String, u64, Hsla, TileTarget, String)> = Vec::new();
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
                rgb(0x1e293b).into(),
                TileTarget::Rest,
                format!("small files  ·  {}", size_text(rest_bytes)),
            ));
        }
        let sizes: Vec<f64> = kept.iter().map(|e| e.1 as f64).collect();
        let rects = squarify(&sizes, area);
        self.tiles = kept
            .into_iter()
            .zip(rects)
            .map(|((label, bytes, color, target, hover), rect)| {
                let selected = match &target {
                    TileTarget::Dir(path) => self.manual.iter().any(|item| &item.path == path),
                    TileTarget::File(_, path, _, _) => {
                        self.manual.iter().any(|item| &item.path == path)
                    }
                    TileTarget::Rest => false,
                };
                Tile {
                    selected,
                    rect,
                    label,
                    bytes,
                    color,
                    target,
                    hover,
                }
            })
            .collect();
    }

    fn map_offset_y(&self) -> f64 {
        (HEADER_H + TOOLBAR_H + if self.show_volumes { VOLUMES_H } else { 0.0 }) as f64
    }

    fn tile_at(&self, event_position: Point<Pixels>) -> Option<Tile> {
        let x = f32::from(event_position.x) as f64;
        let y = f32::from(event_position.y) as f64 - self.map_offset_y();
        self.tiles
            .iter()
            .find(|tile| tile.rect.contains(x, y))
            .cloned()
    }

    fn on_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.search_focused = false;
        self.menu = None;
        let Some(tile) = self.tile_at(event.position) else {
            return;
        };
        if event.modifiers.control || event.modifiers.platform {
            self.toggle_manual(&tile);
            cx.notify();
            return;
        }
        let now = now_secs();
        match tile.target {
            TileTarget::Dir(path) => {
                if event.click_count >= 2 {
                    self.enter_path(&path);
                } else if let Some(disk) = &self.disk {
                    self.inspect = find_node(&disk.root, &path)
                        .map(|node| inspect_node(node, &disk.root.path, now));
                }
                cx.notify();
            }
            TileTarget::File(name, path, bytes, modified) => {
                self.inspect = Some(inspect_file(&name, &path, bytes, modified, now));
                cx.notify();
            }
            TileTarget::Rest => {}
        }
    }

    fn on_hover(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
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

fn folder_color(category: Option<Kind>) -> Hsla {
    match category {
        Some(_) => rgb(0xb91c1c).into(), // bloat red, as upstream
        None => rgb(0x334155).into(),    // neutral glass
    }
}

/// File-extension glass colors from the upstream README.
fn file_color(name: &str) -> Hsla {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let hex = match ext.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" => 0x7e3a5e, // plum
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "svg" | "bmp" => 0xa84a5e, // rose
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => 0x6d4a8a, // violet
        "zip" | "tar" | "gz" | "xz" | "bz2" | "7z" | "rar" | "dmg" | "iso" => 0xa87a2e, // amber
        "pdf" | "doc" | "docx" | "txt" | "md" | "xls" | "xlsx" | "ppt" | "pptx" => 0x8a7a63, // taupe
        _ => 0x475569,
    };
    rgb(hex).into()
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
        if self.view == View::Map {
            self.build_tiles(map_area);
        }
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
                let matched = self.filter.matched_items(&disk.items, &scope, now);
                (
                    matched.len(),
                    matched.iter().map(|item| item.bytes).sum::<u64>(),
                    self.filter.category_sums(&disk.items, &scope, now),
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
                div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .flex_1()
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
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                    this.on_right_click(event, cx);
                                }),
                            )
                            .child(
                                canvas(
                                    |_bounds, _window, _cx| {},
                                    move |bounds, _state, window, cx| {
                                        paint_tiles(&tiles, bounds, window, cx);
                                    },
                                )
                                .size_full(),
                            ),
                    )
                    .children(sidebar_element)
                    .into_any_element()
            }
            View::Cleanup | View::Review => {
                let reviewing = self.view == View::Review;
                let mut results: Vec<&crate::engine::scan::Item> = match &disk {
                    Some(disk) if reviewing => self.selection.selected_items(&disk.items),
                    Some(disk) => self.filter.matched_items(&disk.items, &scope, now),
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
                            .child(div().text_sm().text_color(rgb(0x94a3b8)).child(summary)),
                    )
                    .child(
                        button("home", "Home".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                if let Some(home) = crate::platform::home_dir() {
                                    this.set_root(home, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        button("open-folder", "Open…".to_string(), false).on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.pick_folder(cx);
                            },
                        )),
                    )
                    .child(
                        button("volumes", "Volumes".to_string(), self.show_volumes).on_click(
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
                    ),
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

fn paint_tiles(tiles: &[Tile], bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let origin: Point<Pixels> = bounds.origin;
    for tile in tiles {
        let rect = Bounds {
            origin: origin + point(px(tile.rect.x as f32 + 1.0), px(tile.rect.y as f32 + 1.0)),
            size: size(
                px((tile.rect.w as f32 - 2.0).max(0.0)),
                px((tile.rect.h as f32 - 2.0).max(0.0)),
            ),
        };
        if rect.size.width <= px(0.0) || rect.size.height <= px(0.0) {
            continue;
        }
        if tile.selected {
            let outline = Bounds {
                origin: origin + point(px(tile.rect.x as f32), px(tile.rect.y as f32)),
                size: size(px(tile.rect.w as f32), px(tile.rect.h as f32)),
            };
            window.paint_quad(fill(outline, rgb(0xf8fafc)).corner_radii(px(4.0)));
        }
        window.paint_quad(fill(rect, tile.color).corner_radii(px(3.0)));
        if tile.rect.w > 72.0 && tile.rect.h > 34.0 {
            // shape_line is single-line; paint name and size as two lines.
            let name: SharedString = tile.label.clone().into();
            let size_label: SharedString = size_text(tile.bytes).into();
            for (line_text, dy, font_px) in [(name, 4.0_f32, 13.0_f32), (size_label, 22.0, 11.0)] {
                let run = TextRun {
                    len: line_text.len(),
                    font: window.text_style().font(),
                    color: rgb(0xf8fafc).into(),
                    ..Default::default()
                };
                let line = window
                    .text_system()
                    .shape_line(line_text, px(font_px), &[run], None);
                let _ = line.paint(
                    rect.origin + point(px(6.0), px(dy)),
                    px(font_px + 4.0),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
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
