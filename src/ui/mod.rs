//! GPUI window: header summary, treemap canvas, drill-in navigation.
//! All scan/classify/layout logic lives in `crate::engine`.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, FocusHandle, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, Pixels,
    Point, QuitMode, Render, SharedString, TextAlign, TextRun, Window, WindowBounds, WindowOptions,
    canvas, div, fill, point, px, rgb, size,
};

use crate::engine::classify::Kind;
use crate::engine::format::{age_text, count_text, size_text};
use crate::engine::scan::{Disk, Node, scan};
use crate::engine::treemap::{Rect, squarify};

const HEADER_H: f32 = 64.0;
const FOOTER_H: f32 = 30.0;
const MAX_TILES: usize = 160;
/// Smallest tile area worth drawing, square points (upstream MIN_AREA).
const MIN_TILE_AREA: f64 = 70.0;

#[derive(Clone)]
enum TileTarget {
    Dir(usize),
    File(String, PathBuf, u64, u64),
    Rest,
}

#[derive(Clone)]
struct Tile {
    rect: Rect,
    label: String,
    bytes: u64,
    color: Hsla,
    target: TileTarget,
}

pub struct LeechView {
    root_path: PathBuf,
    disk: Option<Arc<Disk>>,
    scanning: bool,
    /// Child indices from the root to the folder being shown.
    stack: Vec<usize>,
    tiles: Vec<Tile>,
    selected: Option<String>,
    focus_handle: FocusHandle,
}

impl LeechView {
    fn new(root_path: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            root_path,
            disk: None,
            scanning: false,
            stack: Vec::new(),
            tiles: Vec::new(),
            selected: None,
            focus_handle: cx.focus_handle(),
        };
        view.start_scan(cx);
        view
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.scanning = true;
        let root = self.root_path.clone();
        cx.spawn(async move |this, cx| {
            let disk = cx.background_spawn(async move { scan(&root) }).await;
            this.update(cx, |this, cx| {
                this.disk = Some(Arc::new(disk));
                this.scanning = false;
                this.stack.clear();
                this.selected = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn current<'a>(&self, disk: &'a Disk) -> &'a Node {
        let mut node = &disk.root;
        for index in &self.stack {
            match node.children.get(*index) {
                Some(child) => node = child,
                None => break,
            }
        }
        node
    }

    fn breadcrumb(&self, disk: &Disk) -> String {
        let mut parts = vec![disk.root.path.to_string_lossy().into_owned()];
        let mut node = &disk.root;
        for index in &self.stack {
            if let Some(child) = node.children.get(*index) {
                parts.push(child.name.clone());
                node = child;
            }
        }
        parts.join("  /  ")
    }

    fn build_tiles(&mut self, area: Rect) {
        self.tiles.clear();
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let node = self.current(&disk);
        let mut entries: Vec<(String, u64, Hsla, TileTarget)> = Vec::new();
        for (index, child) in node.children.iter().enumerate() {
            if child.bytes == 0 {
                continue;
            }
            entries.push((
                child.name.clone(),
                child.bytes,
                folder_color(child.category),
                TileTarget::Dir(index),
            ));
        }
        for file in &node.loose {
            if file.bytes == 0 {
                continue;
            }
            entries.push((
                file.name.clone(),
                file.bytes,
                file_color(&file.name),
                TileTarget::File(
                    file.name.clone(),
                    file.path.clone(),
                    file.bytes,
                    file.modified,
                ),
            ));
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        // Upstream cell inclusion: at most 160 parts, each at least
        // MIN_AREA square points; the remainder is one "small files" cell.
        let total: u64 = entries.iter().map(|e| e.1).sum();
        let area_pt = (area.w * area.h).max(1.0);
        let min_bytes = (total as f64 * MIN_TILE_AREA / area_pt) as u64 + 1;
        let mut kept: Vec<(String, u64, Hsla, TileTarget)> = Vec::new();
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
            ));
        }
        let entries = kept;
        let sizes: Vec<f64> = entries.iter().map(|e| e.1 as f64).collect();
        let rects = squarify(&sizes, area);
        self.tiles = entries
            .into_iter()
            .zip(rects)
            .map(|((label, bytes, color, target), rect)| Tile {
                rect,
                label,
                bytes,
                color,
                target,
            })
            .collect();
    }

    fn on_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        let pos = event.position;
        let x = f32::from(pos.x) as f64;
        let y = f32::from(pos.y) as f64 - HEADER_H as f64;
        let hit = self
            .tiles
            .iter()
            .find(|tile| tile.rect.contains(x, y))
            .map(|tile| tile.target.clone());
        match hit {
            Some(TileTarget::Dir(index)) => {
                self.stack.push(index);
                self.selected = None;
                cx.notify();
            }
            Some(TileTarget::File(_name, path, bytes, modified)) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                self.selected = Some(format!(
                    "{}  ·  {}  ·  {}",
                    path.display(),
                    size_text(bytes),
                    age_text(now.saturating_sub(modified) / 86_400)
                ));
                cx.notify();
            }
            Some(TileTarget::Rest) | None => {}
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" | "backspace" => {
                if self.stack.pop().is_some() {
                    self.selected = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            "r" if event.keystroke.modifiers.control || event.keystroke.modifiers.platform => {
                self.start_scan(cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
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
        let map_area = Rect::new(
            0.0,
            0.0,
            width as f64,
            (height - HEADER_H - FOOTER_H).max(0.0) as f64,
        );
        self.build_tiles(map_area);
        let tiles = self.tiles.clone();

        let (title, summary) = match &self.disk {
            Some(disk) => {
                let node = self.current(disk);
                (
                    self.breadcrumb(disk),
                    format!(
                        "{}  ·  {} bloat in {} items  ·  {} files{}{}",
                        size_text(node.bytes),
                        size_text(node.bloat_bytes()),
                        count_text(disk.items.len() as u64),
                        count_text(disk.files),
                        {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            format!(
                                "  ·  changed {}",
                                age_text(now.saturating_sub(node.modified) / 86_400)
                            )
                        },
                        if disk.denied > 0 {
                            format!("  ·  {} private", count_text(disk.denied))
                        } else {
                            String::new()
                        },
                    ),
                )
            }
            None => (
                self.root_path.to_string_lossy().into_owned(),
                if self.scanning {
                    "Scanning…".to_string()
                } else {
                    String::new()
                },
            ),
        };
        let footer = self.selected.clone().unwrap_or_else(|| match &self.disk {
            Some(disk) => match disk.items.first() {
                Some(item) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let age = age_text(now.saturating_sub(item.newest) / 86_400);
                    let scope = if item.kind.in_project() {
                        "project"
                    } else {
                        "cache"
                    };
                    format!(
                        "Largest: {} ({}) · {} · last change {} · {} · {}",
                        item.name,
                        item.path.display(),
                        item.kind.label(),
                        age,
                        scope,
                        item.kind.remedy()
                    )
                }
                None => {
                    "Click a folder to enter it · Esc/Backspace goes up · Ctrl+R rescans"
                        .to_string()
                }
            },
            None => "Scanning…".to_string(),
        });
        let can_go_up = !self.stack.is_empty();

        div()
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
                    .gap_4()
                    .px_4()
                    .bg(rgb(0x1e293b))
                    .child(div().text_xl().child("🩸 Leech"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(div().child(title))
                            .child(div().text_sm().text_color(rgb(0x94a3b8)).child(summary)),
                    )
                    .children(can_go_up.then(|| {
                        div()
                            .id("up")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x334155))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x475569)))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.stack.pop();
                                this.selected = None;
                                cx.notify();
                            }))
                            .child("Up")
                    }))
                    .child(
                        div()
                            .id("rescan")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x334155))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x475569)))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.start_scan(cx);
                            }))
                            .child(if self.scanning {
                                "Scanning…"
                            } else {
                                "Rescan"
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            this.on_click(event, window, cx);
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
            .child(
                div()
                    .h(px(FOOTER_H))
                    .flex()
                    .items_center()
                    .px_4()
                    .bg(rgb(0x1e293b))
                    .text_sm()
                    .text_color(rgb(0x94a3b8))
                    .child(footer),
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
