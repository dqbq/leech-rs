//! Nested frame layout: the treemap that goes as deep as there is
//! room, ported from upstream `map.blood` (`fill` / `parts`).
//!
//! A folder large enough on screen is drawn as a titled frame around
//! its own cells, recursively. The result is a flat list in paint
//! order — a frame always comes before the cells inside it, so the
//! last cell containing a point is the front-most one (upstream
//! `hit`). The UI and the CPU rasterizer both consume this list; no
//! GPUI types live here.
//!
//! Rules kept from upstream:
//! - a folder expands iff it is a directory, not a cleanup item, and
//!   its rect is wider and taller than 26 points;
//! - parts of a folder are kept iff their area share is at least
//!   70 square points, at most 160 per folder; the remainder folds
//!   into one REST cell when it is itself large enough;
//! - cell rects are inset by a gap of 5 / 3 / 2 points at depth
//!   0 / 1 / deeper, snapped to half points;
//! - a frame has a head (title band) iff it is wider than 66 and
//!   taller than 48 points; the side pad is 5 at depth 0, else 3,
//!   and the head is 26 / 20 points tall at depth 0 / deeper;
//! - a folder whose only visible part is one openable folder says
//!   nothing, so layout descends through the chain: the title joins
//!   the names (`a/b/c`) and the identity stays the outermost
//!   folder (`top` upstream);
//! - detail mode (the 3D cutaway) expands cleanup items too, down
//!   to depth 8 and rects over 14 points, with no chain collapse
//!   and no head band.
//!
//! Deviations: equal-size parts order by name then path so layout is
//! deterministic across scans (upstream keeps scan order); cells own
//! their names and paths instead of indexing a node arena.

use std::cmp::Reverse;
use std::path::PathBuf;

use super::classify::Kind;
use super::scan::{FileNode, Node};
use super::treemap::{Rect, squarify};

/// The smallest area worth a cell, in square points (`MIN_AREA`).
pub const MIN_CELL_AREA_PT: f64 = 70.0;
/// More parts than this in one folder say nothing (`MAX_PARTS`).
pub const MAX_PARTS: usize = 160;
/// A folder expands only when its rect exceeds this in both axes.
pub const EXPAND_MIN_PT: f64 = 26.0;
/// Detail mode expands down to this depth, exclusive.
pub const DETAIL_MAX_DEPTH: u32 = 8;
/// Detail mode expands rects larger than this in both axes.
pub const DETAIL_MIN_PT: f64 = 14.0;
/// A frame head needs more than this width and height.
pub const HEAD_MIN_W_PT: f64 = 66.0;
pub const HEAD_MIN_H_PT: f64 = 48.0;
/// Title of the remainder cell, as in the flat renderer.
pub const REST_TITLE: &str = "small files";

/// Layout switches. The default is the flat map; `detail` is the
/// 3D cutaway's deeper, item-expanding layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameOptions {
    pub detail: bool,
}

impl FrameOptions {
    pub fn detail() -> Self {
        Self { detail: true }
    }
}

/// One laid-out cell: a leaf tile, a folder frame, or the REST
/// remainder. Frames come before their children in the list.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameCell {
    /// Where the cell belongs, in points, gap inset applied.
    pub rect: Rect,
    /// Nesting depth: 0 for the root's parts.
    pub depth: u32,
    /// Identity path: the outermost folder of a collapsed chain,
    /// else the cell's own path. Empty for REST.
    pub path: PathBuf,
    /// The folder whose parts fill the frame after chain collapse;
    /// equal to `path` when nothing collapsed.
    pub deep_path: PathBuf,
    /// Outermost name; [`REST_TITLE`] for the remainder.
    pub name: String,
    /// Chain names from outermost to deepest (one entry unless a
    /// single-child chain collapsed).
    pub chain: Vec<String>,
    /// `chain` joined with `/`: the frame title.
    pub title: String,
    /// Cleanup kind when this folder is a cleanup item.
    pub kind: Option<Kind>,
    /// Bytes the cell stands for (the outermost folder's total).
    pub bytes: u64,
    /// Bloat bytes inside, for the liquid level.
    pub bloat_bytes: u64,
    pub is_dir: bool,
    /// A cleanup item: drawn as a vessel, never expanded flat.
    pub is_item: bool,
    /// The remainder cell: everything too small to draw.
    pub is_rest: bool,
    /// A folder drawn as a frame around its own cells.
    pub is_group: bool,
    /// The frame carries a title band (see `head_height`).
    pub head: bool,
    /// Title band height in points; 0 when there is no head. In
    /// detail mode frames have no band even when `head` is set.
    pub head_height: f64,
    /// The room inside the frame its children were laid out in.
    pub inner: Option<Rect>,
    /// Index of the enclosing frame, if any. Always smaller.
    pub parent: Option<usize>,
    /// Indices of the direct child cells, in paint order.
    pub children: Vec<usize>,
}

impl FrameCell {
    /// Bloat share of the cell, `0.0..=1.0`: the liquid level.
    pub fn level(&self) -> f64 {
        if self.bytes == 0 {
            0.0
        } else {
            (self.bloat_bytes as f64 / self.bytes as f64).clamp(0.0, 1.0)
        }
    }

    /// The title band rect, when the frame has a head.
    pub fn head_rect(&self) -> Option<Rect> {
        if self.head && self.head_height > 0.0 {
            Some(Rect::new(
                self.rect.x,
                self.rect.y,
                self.rect.w,
                self.head_height,
            ))
        } else {
            None
        }
    }
}

/// Lay out the parts of `root` inside `area` (points), recursively.
/// The root itself gets no cell; its parts are depth 0.
pub fn layout_frames(root: &Node, area: Rect, options: FrameOptions) -> Vec<FrameCell> {
    let mut cells = Vec::new();
    if area.w > 0.0 && area.h > 0.0 {
        fill(root, area, 0, None, options, &mut cells);
    }
    cells
}

/// The front cell under a point: the last one containing it, since
/// frames precede their children. `None` over bare background.
pub fn hit_test(cells: &[FrameCell], x: f64, y: f64) -> Option<usize> {
    cells.iter().rposition(|cell| cell.rect.contains(x, y))
}

/// One visible part of a folder before layout.
enum Part<'a> {
    Dir(&'a Node),
    File(&'a FileNode),
    Rest { bytes: u64, bloat_bytes: u64 },
}

impl Part<'_> {
    fn bytes(&self) -> u64 {
        match self {
            Part::Dir(node) => node.bytes,
            Part::File(file) => file.bytes,
            Part::Rest { bytes, .. } => *bytes,
        }
    }

    fn bloat_bytes(&self) -> u64 {
        match self {
            Part::Dir(node) => node.bloat_bytes(),
            Part::File(_) => 0,
            Part::Rest { bloat_bytes, .. } => *bloat_bytes,
        }
    }

    fn name(&self) -> &str {
        match self {
            Part::Dir(node) => &node.name,
            Part::File(file) => &file.name,
            Part::Rest { .. } => REST_TITLE,
        }
    }

    fn path(&self) -> PathBuf {
        match self {
            Part::Dir(node) => node.path.clone(),
            Part::File(file) => file.path.clone(),
            Part::Rest { .. } => PathBuf::new(),
        }
    }

    fn kind(&self) -> Option<Kind> {
        match self {
            Part::Dir(node) => node.category,
            _ => None,
        }
    }

    /// Upstream `opens`: a directory that is not a cleanup item.
    fn opens(&self) -> bool {
        matches!(self, Part::Dir(node) if node.category.is_none())
    }

    fn is_item(&self) -> bool {
        self.kind().is_some()
    }
}

/// The parts of `node` large enough to draw in `area` square
/// points, largest first, plus the REST remainder (upstream
/// `parts`). Ties break by name then path for determinism.
fn parts<'a>(node: &'a Node, area: f64) -> Vec<Part<'a>> {
    let mut all: Vec<Part<'a>> = Vec::new();
    for child in &node.children {
        if child.bytes > 0 {
            all.push(Part::Dir(child));
        }
    }
    for file in &node.loose {
        if file.bytes > 0 {
            all.push(Part::File(file));
        }
    }
    let total: u64 = all.iter().map(Part::bytes).sum();
    if total == 0 || area <= 0.0 {
        return Vec::new();
    }
    let least = (total as f64 * MIN_CELL_AREA_PT / area.max(1.0)) as u64;
    let least = least.saturating_add(1);
    let mut kept: Vec<Part<'a>> = Vec::new();
    let mut rest_bytes: u64 = 0;
    let mut rest_bloat: u64 = 0;
    for part in all {
        if part.bytes() >= least {
            kept.push(part);
        } else {
            rest_bytes = rest_bytes.saturating_add(part.bytes());
            rest_bloat = rest_bloat.saturating_add(part.bloat_bytes());
        }
    }
    sort_parts(&mut kept);
    if kept.len() > MAX_PARTS {
        for part in kept.drain(MAX_PARTS..) {
            rest_bytes = rest_bytes.saturating_add(part.bytes());
            rest_bloat = rest_bloat.saturating_add(part.bloat_bytes());
        }
    }
    if !kept.is_empty() && rest_bytes >= least {
        kept.push(Part::Rest {
            bytes: rest_bytes,
            bloat_bytes: rest_bloat,
        });
        sort_parts(&mut kept);
    }
    kept
}

fn sort_parts(parts: &mut [Part<'_>]) {
    parts.sort_by(|a, b| {
        Reverse(a.bytes())
            .cmp(&Reverse(b.bytes()))
            .then_with(|| a.name().cmp(b.name()))
            .then_with(|| a.path().cmp(&b.path()))
    });
}

/// Snaps to half points, which are whole pixels on a Retina screen
/// (upstream `crisp`).
fn crisp(value: f64) -> f64 {
    (value * 2.0 + 0.5).floor() * 0.5
}

/// Lay out `node`'s parts in `area`; returns the indices of the
/// direct cells created, in paint order.
fn fill(
    node: &Node,
    area: Rect,
    depth: u32,
    parent: Option<usize>,
    options: FrameOptions,
    cells: &mut Vec<FrameCell>,
) -> Vec<usize> {
    let visible = parts(node, area.area());
    let sizes: Vec<f64> = visible.iter().map(|part| part.bytes() as f64).collect();
    let gap = match depth {
        0 => 5.0,
        1 => 3.0,
        _ => 2.0,
    };
    let rects = squarify(&sizes, area);
    let mut direct = Vec::new();
    for (part, raw) in visible.into_iter().zip(rects) {
        let x = crisp(raw.x + gap * 0.5);
        let y = crisp(raw.y + gap * 0.5);
        let rect = Rect::new(
            x,
            y,
            (crisp(raw.x + raw.w - gap * 0.5) - x).max(1.0),
            (crisp(raw.y + raw.h - gap * 0.5) - y).max(1.0),
        );
        let expand = match &part {
            Part::Dir(_) if options.detail => {
                depth < DETAIL_MAX_DEPTH && rect.w > DETAIL_MIN_PT && rect.h > DETAIL_MIN_PT
            }
            Part::Dir(_) => part.opens() && rect.w > EXPAND_MIN_PT && rect.h > EXPAND_MIN_PT,
            _ => false,
        };
        let mut cell = FrameCell {
            rect,
            depth,
            path: part.path(),
            deep_path: part.path(),
            name: part.name().to_string(),
            chain: vec![part.name().to_string()],
            title: part.name().to_string(),
            kind: part.kind(),
            bytes: part.bytes(),
            bloat_bytes: part.bloat_bytes(),
            is_dir: matches!(part, Part::Dir(_)),
            is_item: part.is_item(),
            is_rest: matches!(part, Part::Rest { .. }),
            is_group: false,
            head: false,
            head_height: 0.0,
            inner: None,
            parent,
            children: Vec::new(),
        };
        if !expand {
            direct.push(cells.len());
            cells.push(cell);
            continue;
        }
        let Part::Dir(top) = part else {
            unreachable!("only directories expand");
        };
        cell.head = rect.w > HEAD_MIN_W_PT && rect.h > HEAD_MIN_H_PT;
        let side = if depth == 0 { 5.0 } else { 3.0 };
        let head = if options.detail || !cell.head {
            side
        } else if depth == 0 {
            26.0
        } else {
            20.0
        };
        cell.head_height = if cell.head && !options.detail {
            head
        } else {
            0.0
        };
        let room = Rect::new(
            rect.x + side - 1.0,
            rect.y + head - 1.0,
            (rect.w - 2.0 * side + 2.0).max(0.0),
            (rect.h - head - side + 2.0).max(0.0),
        );
        // A folder with nothing but one folder in it says nothing,
        // so look further down; identity stays the outermost.
        let mut deep = top;
        let mut inner = parts(deep, room.area());
        if !options.detail {
            while inner.len() == 1 && inner[0].opens() {
                let next = match &inner[0] {
                    Part::Dir(node) => *node,
                    _ => break,
                };
                deep = next;
                cell.chain.push(deep.name.clone());
                inner = parts(deep, room.area());
            }
        }
        cell.title = cell.chain.join("/");
        cell.deep_path = deep.path.clone();
        cell.is_group = if options.detail {
            !inner.is_empty()
        } else {
            inner.len() > 1 || (inner.len() == 1 && inner[0].is_item())
        };
        if cell.is_group {
            cell.inner = Some(room);
        }
        let index = cells.len();
        direct.push(index);
        cells.push(cell);
        if cells[index].is_group {
            let children = fill(deep, room, depth + 1, Some(index), options, cells);
            cells[index].children = children;
        }
    }
    direct
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::scan::EntryId;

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

    fn dir(name: &str, bytes: u64, children: Vec<Node>, loose: Vec<FileNode>) -> Node {
        node(name, bytes, None, children, loose)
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

    /// root { big/ {a.bin, b.bin}, small/ {c.bin} }
    fn fixture() -> Node {
        dir(
            "root",
            1_000_000,
            vec![
                dir(
                    "big",
                    800_000,
                    vec![],
                    vec![file("a.bin", 500_000), file("b.bin", 300_000)],
                ),
                dir("small", 200_000, vec![], vec![file("c.bin", 200_000)]),
            ],
            vec![],
        )
    }

    fn layout(root: &Node, w: f64, h: f64) -> Vec<FrameCell> {
        layout_frames(root, Rect::new(0.0, 0.0, w, h), FrameOptions::default())
    }

    fn layout_detail(root: &Node, w: f64, h: f64) -> Vec<FrameCell> {
        layout_frames(root, Rect::new(0.0, 0.0, w, h), FrameOptions::detail())
    }

    #[test]
    fn large_folder_expands_small_rect_does_not() {
        let cells = layout(&fixture(), 800.0, 600.0);
        let big = cells.iter().find(|c| c.name == "big").expect("big cell");
        assert!(big.is_group);
        assert_eq!(big.children.len(), 2);
        assert!(big.inner.is_some());
        for child in &big.children {
            let big_index = cells.iter().position(|c| c.name == "big").unwrap();
            assert_eq!(cells[*child].parent, Some(big_index));
            assert_eq!(cells[*child].depth, 1);
        }
        // In a tiny area nothing clears the 26pt expansion bar
        // (upstream `map.blood`: `r.w > 26.0 && r.h > 26.0` on the
        // gap-inset rect). At 40x40 the 80% folder's rect is about
        // 27x35pt, so it does expand; 30x30 keeps every rect at or
        // under the bar in at least one axis.
        let tiny = layout(&fixture(), 30.0, 30.0);
        assert!(tiny.iter().all(|c| !c.is_group));
        assert!(
            tiny.iter()
                .all(|c| c.rect.w <= EXPAND_MIN_PT || c.rect.h <= EXPAND_MIN_PT)
        );
    }

    #[test]
    fn cleanup_item_never_expands_flat_but_does_in_detail() {
        let root = dir(
            "root",
            1_000_000,
            vec![node(
                "node_modules",
                1_000_000,
                Some(Kind::Node),
                vec![dir("pkg", 600_000, vec![], vec![file("x.js", 600_000)])],
                vec![file("y.js", 400_000)],
            )],
            vec![],
        );
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let flat = layout_frames(&root, area, FrameOptions::default());
        let item = flat.iter().find(|c| c.is_item).expect("item cell");
        assert!(!item.is_group);
        assert_eq!(item.level(), 1.0);
        let detail = layout_frames(&root, area, FrameOptions::detail());
        let item = detail.iter().find(|c| c.is_item).expect("item cell");
        assert!(item.is_group);
        assert!(!item.children.is_empty());
    }

    #[test]
    fn single_child_chain_collapses_with_joined_title() {
        let root = dir(
            "root",
            1_000_000,
            vec![dir(
                "a",
                1_000_000,
                vec![dir(
                    "b",
                    1_000_000,
                    vec![dir(
                        "c",
                        1_000_000,
                        vec![],
                        vec![file("one.bin", 600_000), file("two.bin", 400_000)],
                    )],
                    vec![],
                )],
                vec![],
            )],
            vec![],
        );
        let cells = layout(&root, 800.0, 600.0);
        let frame = &cells[0];
        assert_eq!(frame.title, "a/b/c");
        assert_eq!(frame.chain, ["a", "b", "c"]);
        assert_eq!(frame.name, "a");
        assert!(frame.path.ends_with("a"));
        assert!(frame.deep_path.ends_with("c"));
        assert!(frame.is_group);
        assert_eq!(frame.children.len(), 2);
        // Detail mode does not collapse.
        let detail = layout_detail(&root, 800.0, 600.0);
        assert_eq!(detail[0].title, "a");
    }

    #[test]
    fn rest_aggregates_parts_below_the_area_floor() {
        let mut loose = vec![file("huge.bin", 10_000_000)];
        for i in 0..50 {
            loose.push(file(&format!("tiny{i}.bin"), 20_000));
        }
        let root = dir("root", 11_000_000, vec![], loose);
        // 400x300pt: least = 11e6 * 70 / 120000 + 1 = 6417, so the
        // 20k files each clear it; shrink the area to fold them.
        let cells = layout(&root, 100.0, 75.0);
        let rest = cells.iter().find(|c| c.is_rest).expect("rest cell");
        assert_eq!(rest.bytes, 50 * 20_000);
        assert_eq!(rest.title, REST_TITLE);
        assert!(cells.iter().any(|c| c.name == "huge.bin"));
        assert_eq!(cells.len(), 2);
    }

    #[test]
    fn at_most_max_parts_per_folder() {
        let loose: Vec<FileNode> = (0..300)
            .map(|i| file(&format!("f{i:03}.bin"), 10_000))
            .collect();
        let root = dir("root", 3_000_000, vec![], loose);
        let cells = layout(&root, 4000.0, 3000.0);
        // 160 kept files plus one REST for the other 140.
        assert_eq!(cells.len(), MAX_PARTS + 1);
        let rest = cells.iter().find(|c| c.is_rest).expect("rest cell");
        assert_eq!(rest.bytes, 140 * 10_000);
    }

    #[test]
    fn head_geometry_follows_depth_and_size() {
        let cells = layout(&fixture(), 800.0, 600.0);
        let big = cells.iter().find(|c| c.name == "big").expect("big cell");
        assert!(big.head);
        assert_eq!(big.head_height, 26.0);
        let head = big.head_rect().expect("head rect");
        assert_eq!(head.y, big.rect.y);
        assert_eq!(head.h, 26.0);
        let inner = big.inner.expect("inner room");
        // Room starts below the head, inset by the side pad.
        assert!((inner.y - (big.rect.y + 25.0)).abs() < 0.01);
        assert!((inner.x - (big.rect.x + 4.0)).abs() < 0.01);
        for child in &big.children {
            let child = &cells[*child];
            assert!(child.rect.y >= inner.y - 0.01);
            assert!(child.rect.x >= inner.x - 0.01);
        }
        // A frame too short for a head gets none.
        let squat = layout(&fixture(), 800.0, 50.0);
        assert!(squat.iter().all(|c| c.head_height == 0.0));
    }

    #[test]
    fn sibling_areas_track_bytes_and_stay_inside() {
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let cells = layout_frames(&fixture(), area, FrameOptions::default());
        let top: Vec<&FrameCell> = cells.iter().filter(|c| c.depth == 0).collect();
        assert_eq!(top.len(), 2);
        // Gap insets shave a little, but shares stay close to 80/20.
        let share = top[0].rect.area() / (top[0].rect.area() + top[1].rect.area());
        assert!((share - 0.8).abs() < 0.02, "share {share}");
        for cell in &cells {
            assert!(cell.rect.x >= -0.01 && cell.rect.y >= -0.01);
            assert!(cell.rect.x + cell.rect.w <= area.w + 0.01);
            assert!(cell.rect.y + cell.rect.h <= area.h + 0.01);
            assert!(cell.rect.w >= 1.0 && cell.rect.h >= 1.0);
        }
        // Paint order: parents precede children, hit finds the leaf.
        let big = cells.iter().position(|c| c.name == "big").unwrap();
        let leaf = cells[big].children[0];
        assert!(big < leaf);
        let r = cells[leaf].rect;
        assert_eq!(
            hit_test(&cells, r.x + r.w / 2.0, r.y + r.h / 2.0),
            Some(leaf)
        );
        assert_eq!(hit_test(&cells, -5.0, -5.0), None);
    }

    #[test]
    fn layout_sweep_window_sizes_never_panics() {
        // Regression sweep for the v0.3.0 startup clamp crash:
        // every window size from tiny to 4K, fractional scales,
        // must lay out finite, non-negative rects.
        let root = fixture();
        for width in [
            0.0, 1.0, 17.0, 320.0, 741.2, 800.0, 1024.0, 1440.0, 1920.0, 3840.0,
        ] {
            for height in [0.0, 1.0, 3.91, 200.0, 600.0, 900.0, 2160.0] {
                for scale in [0.5, 1.0, 1.25, 1.5, 2.0] {
                    let cells = layout(&root, width * scale, height * scale);
                    for cell in &cells {
                        assert!(cell.rect.x.is_finite() && cell.rect.y.is_finite());
                        assert!(cell.rect.w >= 0.0 && cell.rect.h >= 0.0);
                    }
                    let _ = layout_detail(&root, width * scale, height * scale);
                }
            }
        }
    }

    #[test]
    fn empty_root_and_zero_area_layout_nothing() {
        let root = dir("root", 0, vec![], vec![]);
        assert!(layout(&root, 800.0, 600.0).is_empty());
        assert!(layout(&fixture(), 0.0, 600.0).is_empty());
    }
}
