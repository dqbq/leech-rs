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
//!   and no head band;
//! - matches-only mode weights every part by its bloat bytes
//!   instead of its total bytes (upstream `parts(matches)`), so
//!   area shows matching folder sizes and the REST cell reads
//!   "other matches"; below a selected cleanup item in detail
//!   mode all bytes count again (the subset rule), because the
//!   disk keeps match totals on the item and its ancestors only;
//! - worktrees mode focused on a cleanup item whose bloat is
//!   its whole size is one cell filling the map (upstream
//!   `cells`), not a frame of its children.
//!
//! The denominator of a folder's parts is the folder's own
//! total (`node.bytes`, or its bloat in matches-only), never
//! the sum of the parts that happen to be listed: REST is the
//! remainder `total - kept`, so unlisted bytes still take
//! their area. All byte sums saturate.
//!
//! Deviations: equal-size parts order by name then path so layout is
//! deterministic across scans (upstream keeps scan order); cells own
//! their names and paths instead of indexing a node arena.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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
/// Title of the remainder cell in matches-only mode (upstream
/// `label`: REST reads "other matches" there).
pub const REST_MATCHES_TITLE: &str = "other matches";

/// Layout switches. The default is the flat map; `detail` is the
/// 3D cutaway's deeper, item-expanding layout; `matches_only`
/// weights parts by bloat bytes; `worktrees` enables the
/// single-cell worktree focus. Fields are additive: construct
/// with `default()`/`detail()` and the `with_*` builders rather
/// than a struct literal, so new switches do not break callers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameOptions {
    pub detail: bool,
    pub matches_only: bool,
    pub worktrees: bool,
}

impl FrameOptions {
    pub fn detail() -> Self {
        Self {
            detail: true,
            ..Self::default()
        }
    }

    pub fn with_detail(mut self, detail: bool) -> Self {
        self.detail = detail;
        self
    }

    pub fn with_matches_only(mut self, matches_only: bool) -> Self {
        self.matches_only = matches_only;
        self
    }

    pub fn with_worktrees(mut self, worktrees: bool) -> Self {
        self.worktrees = worktrees;
        self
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
    /// Bytes the cell stands for: its layout weight, which is
    /// the outermost folder's total, or its bloat total in
    /// matches-only mode (upstream `Cell.bytes` is the part
    /// weight either way, and labels print it).
    pub bytes: u64,
    /// Bloat bytes inside the deepest folder of a collapsed
    /// chain (upstream `aim` reads `bloat(c.node)`, and `node`
    /// is the deep end), for the liquid level.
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
    if !(area.w > 0.0 && area.h > 0.0 && area.w.is_finite() && area.h.is_finite()) {
        return cells;
    }
    let mut cache = BloatCache::default();
    // Worktree focus: a selected item that is all bloat is one
    // cell filling the map (upstream `cells`). Detail layout is
    // the cutaway's per-layer fill, which upstream calls
    // directly and never collapses this way.
    if options.worktrees
        && !options.detail
        && root.category.is_some()
        && bloat_of(root, &mut cache) == root.bytes
    {
        cells.push(FrameCell {
            rect: area,
            depth: 0,
            path: root.path.clone(),
            deep_path: root.path.clone(),
            name: root.name.clone(),
            chain: vec![root.name.clone()],
            title: root.name.clone(),
            kind: root.category,
            bytes: root.bytes,
            bloat_bytes: root.bytes,
            is_dir: true,
            is_item: true,
            is_rest: false,
            is_group: false,
            head: false,
            head_height: 0.0,
            inner: None,
            parent: None,
            children: Vec::new(),
        });
        return cells;
    }
    let mut ctx = FillContext {
        options,
        cache: &mut cache,
        cells: &mut cells,
    };
    fill(root, area, 0, None, options.matches_only, &mut ctx);
    cells
}

/// Memoized bloat totals for one layout, keyed by node address
/// (the tree outlives the layout and never moves during it).
/// `Node::bloat_bytes` walks the whole subtree, so calling it
/// per part made layout quadratic in tree size; here every
/// node is summed once, saturating.
#[derive(Default)]
struct BloatCache {
    by_node: HashMap<usize, u64>,
}

fn bloat_of(node: &Node, cache: &mut BloatCache) -> u64 {
    let key = node as *const Node as usize;
    if let Some(hit) = cache.by_node.get(&key) {
        return *hit;
    }
    let total = if node.category.is_some() {
        node.bytes
    } else {
        node.children.iter().fold(0u64, |sum, child| {
            sum.saturating_add(bloat_of(child, cache))
        })
    };
    cache.by_node.insert(key, total);
    total
}

/// The front cell under a point: the last one containing it, since
/// frames precede their children. `None` over bare background.
pub fn hit_test(cells: &[FrameCell], x: f64, y: f64) -> Option<usize> {
    cells.iter().rposition(|cell| cell.rect.contains(x, y))
}

/// One visible part of a folder before layout. `weight` is what
/// the treemap sizes by (total bytes, or bloat bytes in
/// matches-only); `bloat_bytes` is cached at construction so no
/// part ever re-walks a subtree.
enum Part<'a> {
    Dir {
        node: &'a Node,
        weight: u64,
        bloat_bytes: u64,
    },
    File {
        file: &'a FileNode,
        weight: u64,
    },
    Rest {
        weight: u64,
        bloat_bytes: u64,
        matches: bool,
    },
}

impl Part<'_> {
    fn weight(&self) -> u64 {
        match self {
            Part::Dir { weight, .. } | Part::File { weight, .. } | Part::Rest { weight, .. } => {
                *weight
            }
        }
    }

    fn bloat_bytes(&self) -> u64 {
        match self {
            Part::Dir { bloat_bytes, .. } | Part::Rest { bloat_bytes, .. } => *bloat_bytes,
            Part::File { .. } => 0,
        }
    }

    fn name(&self) -> &str {
        match self {
            Part::Dir { node, .. } => &node.name,
            Part::File { file, .. } => &file.name,
            Part::Rest { matches, .. } => {
                if *matches {
                    REST_MATCHES_TITLE
                } else {
                    REST_TITLE
                }
            }
        }
    }

    /// Borrowed identity path; sorting compares these directly
    /// instead of cloning a `PathBuf` per comparison.
    fn path_ref(&self) -> Option<&Path> {
        match self {
            Part::Dir { node, .. } => Some(&node.path),
            Part::File { file, .. } => Some(&file.path),
            Part::Rest { .. } => None,
        }
    }

    fn path(&self) -> PathBuf {
        self.path_ref().map(Path::to_path_buf).unwrap_or_default()
    }

    fn kind(&self) -> Option<Kind> {
        match self {
            Part::Dir { node, .. } => node.category,
            _ => None,
        }
    }

    /// Upstream `opens`: a directory that is not a cleanup item.
    fn opens(&self) -> bool {
        matches!(self, Part::Dir { node, .. } if node.category.is_none())
    }

    fn is_item(&self) -> bool {
        self.kind().is_some()
    }
}

/// The parts of `node` large enough to draw in `area` square
/// points, largest first, plus the REST remainder (upstream
/// `parts`). The denominator is the node's own total — bloat
/// in matches-only, bytes otherwise — and REST is the
/// remainder `total - kept`, so bytes no part lists (below the
/// area floor, past `MAX_PARTS`, or unlisted entirely) still
/// take their share. Ties break by name then path for
/// determinism.
fn parts<'a>(node: &'a Node, area: f64, matches: bool, cache: &mut BloatCache) -> Vec<Part<'a>> {
    let total = if matches {
        bloat_of(node, cache)
    } else {
        node.bytes
    };
    if total == 0 || !(area > 0.0 && area.is_finite()) {
        return Vec::new();
    }
    let least = ((total as f64 * MIN_CELL_AREA_PT / area.max(1.0)) as u64).saturating_add(1);
    let mut kept: Vec<Part<'a>> = Vec::new();
    let mut kept_weight: u64 = 0;
    let mut kept_bloat: u64 = 0;
    for child in &node.children {
        let bloat = bloat_of(child, cache);
        let weight = if matches { bloat } else { child.bytes };
        if weight >= least {
            kept_weight = kept_weight.saturating_add(weight);
            kept_bloat = kept_bloat.saturating_add(bloat);
            kept.push(Part::Dir {
                node: child,
                weight,
                bloat_bytes: bloat,
            });
        }
    }
    if !matches {
        // Loose files carry no bloat, so in matches-only their
        // weight is zero and they never clear the floor.
        for file in &node.loose {
            if file.bytes >= least {
                kept_weight = kept_weight.saturating_add(file.bytes);
                kept.push(Part::File {
                    file,
                    weight: file.bytes,
                });
            }
        }
    }
    sort_parts(&mut kept);
    if kept.len() > MAX_PARTS {
        for part in kept.drain(MAX_PARTS..) {
            kept_weight = kept_weight.saturating_sub(part.weight());
            kept_bloat = kept_bloat.saturating_sub(part.bloat_bytes());
        }
    }
    let rest_weight = total.saturating_sub(kept_weight);
    if !kept.is_empty() && rest_weight >= least {
        // REST bloat is the same remainder on the bloat total:
        // in matches-only that is the weight itself (level 1,
        // though upstream never aims REST); otherwise the
        // node's bloat minus what the kept parts carry.
        let rest_bloat = if matches {
            rest_weight
        } else {
            bloat_of(node, cache).saturating_sub(kept_bloat)
        };
        kept.push(Part::Rest {
            weight: rest_weight,
            bloat_bytes: rest_bloat,
            matches,
        });
        sort_parts(&mut kept);
    }
    kept
}

fn sort_parts(parts: &mut [Part<'_>]) {
    parts.sort_by(|a, b| {
        Reverse(a.weight())
            .cmp(&Reverse(b.weight()))
            .then_with(|| a.name().cmp(b.name()))
            .then_with(|| a.path_ref().cmp(&b.path_ref()))
    });
}

/// Snaps to half points, which are whole pixels on a Retina screen
/// (upstream `crisp`).
fn crisp(value: f64) -> f64 {
    (value * 2.0 + 0.5).floor() * 0.5
}

/// State shared by every recursive [`fill`] call in one layout:
/// the switches, the bloat memo, and the cells in paint order.
struct FillContext<'a> {
    options: FrameOptions,
    cache: &'a mut BloatCache,
    cells: &'a mut Vec<FrameCell>,
}

/// Lay out `node`'s parts in `area`; returns the indices of the
/// direct cells created, in paint order. `matches` is the
/// matches-only weighting in force at this node, which the
/// subset rule can switch off below a selected cleanup item.
fn fill(
    node: &Node,
    area: Rect,
    depth: u32,
    parent: Option<usize>,
    matches: bool,
    ctx: &mut FillContext<'_>,
) -> Vec<usize> {
    let visible = parts(node, area.area(), matches, ctx.cache);
    let sizes: Vec<f64> = visible.iter().map(|part| part.weight() as f64).collect();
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
            Part::Dir { .. } if ctx.options.detail => {
                depth < DETAIL_MAX_DEPTH && rect.w > DETAIL_MIN_PT && rect.h > DETAIL_MIN_PT
            }
            Part::Dir { .. } => part.opens() && rect.w > EXPAND_MIN_PT && rect.h > EXPAND_MIN_PT,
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
            bytes: part.weight(),
            bloat_bytes: part.bloat_bytes(),
            is_dir: matches!(part, Part::Dir { .. }),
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
            direct.push(ctx.cells.len());
            ctx.cells.push(cell);
            continue;
        }
        let Part::Dir { node: top, .. } = part else {
            unreachable!("only directories expand");
        };
        cell.head = rect.w > HEAD_MIN_W_PT && rect.h > HEAD_MIN_H_PT;
        let side = if depth == 0 { 5.0 } else { 3.0 };
        let head = if ctx.options.detail || !cell.head {
            side
        } else if depth == 0 {
            26.0
        } else {
            20.0
        };
        cell.head_height = if cell.head && !ctx.options.detail {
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
        // Below a selected cleanup item all bytes count: the
        // subset rule (upstream `subset`). Match totals live on
        // the item and its ancestors only, so detail layout
        // inside the item weights by total bytes again.
        let subset = matches && !(ctx.options.detail && top.category.is_some());
        // A folder with nothing but one folder in it says nothing,
        // so look further down; identity stays the outermost.
        let mut deep = top;
        let mut inner = parts(deep, room.area(), subset, ctx.cache);
        if !ctx.options.detail {
            while inner.len() == 1 && inner[0].opens() {
                let next = match &inner[0] {
                    Part::Dir { node, .. } => *node,
                    _ => break,
                };
                deep = next;
                cell.chain.push(deep.name.clone());
                inner = parts(deep, room.area(), subset, ctx.cache);
            }
        }
        cell.title = cell.chain.join("/");
        cell.deep_path = deep.path.clone();
        // The level reads the deep folder's bloat (upstream
        // `aim` on `c.node`), not the outermost folder's.
        cell.bloat_bytes = bloat_of(deep, ctx.cache);
        cell.is_group = if ctx.options.detail {
            !inner.is_empty()
        } else {
            inner.len() > 1 || (inner.len() == 1 && inner[0].is_item())
        };
        if cell.is_group {
            cell.inner = Some(room);
        } else {
            // A folder that did not become a frame has no head:
            // clear the band computed above so painters and
            // label passes never see a head on a leaf.
            cell.head = false;
            cell.head_height = 0.0;
        }
        let index = ctx.cells.len();
        direct.push(index);
        ctx.cells.push(cell);
        if ctx.cells[index].is_group {
            let children = fill(deep, room, depth + 1, Some(index), subset, ctx);
            ctx.cells[index].children = children;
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
    #[test]
    fn matches_only_weights_by_bloat_and_rest_reads_other_matches() {
        // root { proj/ { node_modules 600k, src loose 400k },
        //        docs/ { loose 500k }, loose file 500k }
        // Bloat total is 600k; everything else weighs nothing.
        let root = dir(
            "root",
            2_000_000,
            vec![
                dir(
                    "proj",
                    1_000_000,
                    vec![node(
                        "node_modules",
                        600_000,
                        Some(Kind::Node),
                        vec![],
                        vec![],
                    )],
                    vec![file("src.bin", 400_000)],
                ),
                dir("docs", 500_000, vec![], vec![file("d.bin", 500_000)]),
            ],
            vec![file("loose.bin", 500_000)],
        );
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let cells = layout_frames(&root, area, FrameOptions::default().with_matches_only(true));
        // Only proj (weight = its 600k bloat, not its 1M total)
        // and inside it only the item; docs and the loose file
        // take no area at all.
        let proj = cells.iter().find(|c| c.name == "proj").expect("proj");
        assert_eq!(proj.bytes, 600_000);
        assert_eq!(proj.level(), 1.0);
        assert!(cells.iter().all(|c| c.name != "docs"));
        assert!(cells.iter().all(|c| c.name != "loose.bin"));
        assert!(cells.iter().any(|c| c.name == "node_modules"));

        // Many tiny matches fold into REST, labelled for matches.
        let mut children = vec![node("big", 10_000_000, Some(Kind::Node), vec![], vec![])];
        for i in 0..50 {
            children.push(node(
                &format!("tiny{i}"),
                20_000,
                Some(Kind::Node),
                vec![],
                vec![],
            ));
        }
        let root = dir("root", 11_000_000, children, vec![]);
        let cells = layout_frames(
            &root,
            Rect::new(0.0, 0.0, 100.0, 75.0),
            FrameOptions::default().with_matches_only(true),
        );
        let rest = cells.iter().find(|c| c.is_rest).expect("rest");
        assert_eq!(rest.title, REST_MATCHES_TITLE);
        assert_eq!(rest.name, "other matches");
        assert_eq!(rest.bytes, 50 * 20_000);
    }

    #[test]
    fn detail_below_a_selected_item_counts_all_bytes() {
        // Subset rule: matches-only + detail expands the item,
        // and inside it parts weigh by total bytes again.
        let root = dir(
            "root",
            1_000_000,
            vec![node(
                "node_modules",
                1_000_000,
                Some(Kind::Node),
                vec![
                    dir("pkg", 600_000, vec![], vec![file("x.js", 600_000)]),
                    dir("other", 400_000, vec![], vec![file("y.js", 400_000)]),
                ],
                vec![],
            )],
            vec![],
        );
        let cells = layout_frames(
            &root,
            Rect::new(0.0, 0.0, 800.0, 600.0),
            FrameOptions::detail().with_matches_only(true),
        );
        let item = cells.iter().find(|c| c.is_item).expect("item");
        assert!(item.is_group);
        // Children keep full-byte weights (600k/400k), not the
        // zero bloat they carry below the item.
        let weights: Vec<u64> = item.children.iter().map(|i| cells[*i].bytes).collect();
        assert!(weights.contains(&600_000), "{weights:?}");
        assert!(weights.contains(&400_000), "{weights:?}");
    }

    #[test]
    fn denominator_is_node_total_and_rest_is_the_remainder() {
        // Root claims 2M but lists only 1M of children: the
        // unlisted 1M is REST, sized by the node denominator.
        let root = dir(
            "root",
            2_000_000,
            vec![dir("a", 1_000_000, vec![], vec![file("a.bin", 1_000_000)])],
            vec![],
        );
        let cells = layout(&root, 800.0, 600.0);
        let rest = cells.iter().find(|c| c.is_rest).expect("rest");
        assert_eq!(rest.bytes, 1_000_000);
        assert_eq!(rest.title, REST_TITLE);
        // Saturating sums: absurd totals do not panic or wrap.
        let root = dir(
            "root",
            u64::MAX,
            vec![
                node("x", u64::MAX - 1, Some(Kind::Node), vec![], vec![]),
                node("y", u64::MAX - 1, Some(Kind::Node), vec![], vec![]),
            ],
            vec![],
        );
        let cells = layout_frames(
            &root,
            Rect::new(0.0, 0.0, 800.0, 600.0),
            FrameOptions::default().with_matches_only(true),
        );
        assert!(!cells.is_empty());
    }

    #[test]
    fn worktree_focus_is_a_single_cell() {
        let root = node(
            "wt",
            1_000_000,
            Some(Kind::Tree),
            vec![dir("src", 1_000_000, vec![], vec![file("a.rs", 1_000_000)])],
            vec![],
        );
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let cells = layout_frames(&root, area, FrameOptions::default().with_worktrees(true));
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].rect, area);
        assert!(cells[0].is_item && !cells[0].is_group && !cells[0].head);
        // Without worktrees mode the same root lays out children.
        let cells = layout_frames(&root, area, FrameOptions::default());
        assert!(cells.iter().any(|c| c.name == "src"));
    }

    #[test]
    fn non_group_clears_head_and_level_reads_deep_bloat() {
        // a/ { b/ { item 300k, loose 700k } }: chain collapses
        // to a/b; bloat is the deep folder's 300k.
        let root = dir(
            "root",
            1_000_000,
            vec![dir(
                "a",
                1_000_000,
                vec![dir(
                    "b",
                    1_000_000,
                    vec![node("nm", 300_000, Some(Kind::Node), vec![], vec![])],
                    vec![file("big.bin", 700_000)],
                )],
                vec![],
            )],
            vec![],
        );
        let cells = layout(&root, 800.0, 600.0);
        let frame = &cells[0];
        assert_eq!(frame.title, "a/b");
        assert_eq!(frame.bloat_bytes, 300_000);
        // A folder too small inside to group keeps no head.
        let root = dir(
            "root",
            1_000_000,
            vec![dir(
                "only",
                1_000_000,
                vec![],
                vec![file("one.bin", 1_000_000)],
            )],
            vec![],
        );
        let cells = layout(&root, 800.0, 600.0);
        for cell in &cells {
            if !cell.is_group {
                assert!(!cell.head && cell.head_height == 0.0, "{cell:?}");
            }
        }
    }
}
