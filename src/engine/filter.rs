//! Search and range filtering over bloat items, ported from upstream
//! `Disk.measure` in `disk.blood` plus the `AGES` table in `app.blood`
//! and the range labels in `look.blood`.
//!
//! Semantics kept from upstream:
//! - zero-byte items never match;
//! - size and age are minimums, compared against the indexed tables;
//!   the age is measured from the item's touched time (see
//!   [`apply_touched`]);
//! - the query is split on spaces only (Blood `split(" ")`, so a tab
//!   stays inside its term) and every term must appear in the
//!   lowercased `"<path> <kind label>"` text, where the path is the
//!   part below the scan root (upstream `Disk.below`), so searching
//!   for a component of the root itself matches nothing — for
//!   inspect-only items too;
//! - an empty category mask matches every kind;
//! - category totals ignore the category mask, so the user can add
//!   another category after selecting the first.
//!
//! Worktrees mode (`Filters.trees`) hides every non-`Tree` item and
//! vice versa. An item nested inside another matched item is covered
//! by it (upstream `Disk.covered`) and is not listed or counted
//! twice; in the category totals the covering is mask-aware, so a
//! nested item still counts toward its own kind when the covering
//! item's kind is not selected.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::classify::Kind;
use super::scan::{Item, Node};

/// Minimum item size per size-filter step, upstream `MIN_BYTES`.
pub const MIN_BYTES: [u64; 5] = [0, 10_000_000, 100_000_000, 1_000_000_000, 5_000_000_000];

/// Size-filter labels, upstream `SIZE_LABELS` in `look.blood`.
pub const SIZE_LABELS: [&str; 5] = ["Any", "10 MB", "100 MB", "1 GB", "5 GB"];

/// Minimum days since last change per age-filter step, upstream `AGES`.
pub const AGES_DAYS: [u64; 5] = [0, 30, 90, 180, 365];

/// Age-filter labels, upstream `AGE_LABELS` in `look.blood`.
pub const AGE_LABELS: [&str; 5] = ["Any", "1 mo", "3 mo", "6 mo", "1 yr"];

const SECONDS_PER_DAY: u64 = 86_400;

/// Stamp each item's `touched` time: for in-project kinds the
/// later of the item's own newest change and its parent (project)
/// folder's newest change, upstream's item age ("touched = project
/// or own newest"). A `node_modules` untouched for a year inside a
/// project edited yesterday is not a year old. Kinds that do not
/// live in a project keep their own newest as `touched`, as do
/// items whose parent is not in `tree`. `newest` itself is left
/// alone: it stays the folder's own last change.
///
/// The scan builds items from nodes without the parent at hand, so
/// this runs over the finished tree: callers apply it once after a
/// scan (and after each progress snapshot they display), before the
/// age filter, the oldest-first sort, or the inspector read
/// `touched`. It only ever raises `touched`, so re-applying is safe.
pub fn apply_touched(items: &mut [Item], tree: &Node) {
    fn collect(node: &Node, newest_by_path: &mut HashMap<PathBuf, u64>) {
        newest_by_path.insert(node.path.clone(), node.newest);
        for child in &node.children {
            collect(child, newest_by_path);
        }
    }
    let mut newest_by_path = HashMap::new();
    collect(tree, &mut newest_by_path);
    for item in items {
        item.touched = item.touched.max(item.newest);
        if !item.kind.in_project() {
            continue;
        }
        if let Some(parent_newest) = item
            .path
            .parent()
            .and_then(|parent| newest_by_path.get(parent))
        {
            item.touched = item.touched.max(*parent_newest);
        }
    }
}

/// The user's current filter state. Indexes address [`MIN_BYTES`] and
/// [`AGES_DAYS`]; out-of-range indexes behave as step 0 ("Any").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub query: String,
    /// Bitmask of selected kinds, `1 << kind.index()`; 0 means all.
    pub categories: u32,
    pub size_idx: usize,
    pub age_idx: usize,
    /// Worktrees-only mode (upstream `Filters.trees`).
    pub trees: bool,
}

impl Filter {
    /// Whether any filter narrows the results (upstream `Filters.active`,
    /// minus the worktrees flag).
    pub fn active(&self) -> bool {
        self.trees
            || self.age_idx != 0
            || self.size_idx != 0
            || self.categories != 0
            || !self.query.is_empty()
    }

    pub fn toggle_kind(&mut self, kind: Kind) {
        self.categories ^= 1u32 << kind.index();
    }

    pub fn kind_selected(&self, kind: Kind) -> bool {
        self.categories & (1u32 << kind.index()) != 0
    }

    pub fn reset(&mut self) {
        *self = Filter::default();
    }

    /// Whether `item` passes every filter and lies under `scope`
    /// (the scope itself counts as under itself). `root` is the scan
    /// root the query haystack is taken below. `now` is seconds since
    /// the Unix epoch.
    pub fn item_matches(&self, item: &Item, scope: &Path, root: &Path, now: u64) -> bool {
        self.matches(item, scope, root, now, false)
    }

    fn matches(
        &self,
        item: &Item,
        scope: &Path,
        root: &Path,
        now: u64,
        ignore_categories: bool,
    ) -> bool {
        if (item.kind == Kind::Tree) != self.trees {
            return false;
        }
        if item.bytes == 0 || !item.path.starts_with(scope) {
            return false;
        }
        let min_bytes = MIN_BYTES.get(self.size_idx).copied().unwrap_or(0);
        if item.bytes < min_bytes {
            return false;
        }
        let min_age = AGES_DAYS.get(self.age_idx).copied().unwrap_or(0);
        let age_days = now.saturating_sub(item.touched) / SECONDS_PER_DAY;
        if age_days < min_age {
            return false;
        }
        if !ignore_categories && self.categories != 0 && !self.kind_selected(item.kind) {
            return false;
        }
        let query = self.query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        // Upstream searches the path below the scan root, so the
        // root's own components never match — inspect-only items
        // included. `Disk.below` keeps the leading slash
        // (`/dev/app/...`), so the stripped path gets it back:
        // searching `/dev` matches, searching `/home` (a root
        // component) does not. An item not under the root at all
        // searches by its own name below a slash rather than leaking
        // its full path into the haystack.
        let shown = match item.path.strip_prefix(root) {
            Ok(below) => format!("/{}", below.display()),
            Err(_) => format!(
                "/{}",
                item.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| item.name.clone())
            ),
        };
        let haystack = format!("{} {}", shown, item.kind.label()).to_lowercase();
        // Blood splits the query on spaces only; a tab or newline
        // stays inside its term and simply matches nothing. Empty
        // terms from repeated spaces match everything, as upstream.
        query
            .split(' ')
            .filter(|term| !term.is_empty())
            .all(|term| haystack.contains(term))
    }

    /// The items passing the filter under `scope`, in input order
    /// (upstream keeps the size order `Disk.sort` established). An
    /// item nested inside another matched item is covered by it
    /// (upstream `Disk.covered`) and not listed twice, whatever the
    /// kinds: the covering item already accounts for its bytes, and
    /// listing both would let a selection move or count them twice.
    pub fn matched_items<'a>(
        &self,
        items: &'a [Item],
        scope: &Path,
        root: &Path,
        now: u64,
    ) -> Vec<&'a Item> {
        let matched: Vec<&Item> = items
            .iter()
            .filter(|item| self.item_matches(item, scope, root, now))
            .collect();
        // Judge covering shallowest-first so an ancestor wins even
        // when the size order puts an equal-sized descendant first;
        // the result keeps input order. A duplicate path is covered
        // by its first copy.
        let mut by_depth: Vec<usize> = (0..matched.len()).collect();
        by_depth.sort_by_key(|&index| matched[index].path.components().count());
        let mut kept_paths: Vec<&Path> = Vec::new();
        let mut covered = vec![false; matched.len()];
        for index in by_depth {
            let item = matched[index];
            if kept_paths
                .iter()
                .any(|parent| item.path.starts_with(parent))
            {
                covered[index] = true;
            } else {
                kept_paths.push(&item.path);
            }
        }
        matched
            .into_iter()
            .enumerate()
            .filter(|(index, _)| !covered[*index])
            .map(|(_, item)| item)
            .collect()
    }

    /// Bytes and count per kind index under `scope`, respecting query,
    /// size and age but ignoring the category mask (upstream
    /// `Disk.measure` fills `sums` before applying the mask).
    ///
    /// Covering is mask-aware: an item nested inside a counted item
    /// is skipped when the covering item's kind is selected by the
    /// mask (or the mask is empty, selecting everything), because
    /// then its bytes are already inside a total the user is looking
    /// at, and always when both share a kind, whose total must never
    /// double-count. When the covering kind is not selected and the
    /// kinds differ, the nested item still counts toward its own
    /// kind, so selecting that kind later shows the bytes it would
    /// actually list.
    pub fn category_sums(
        &self,
        items: &[Item],
        scope: &Path,
        root: &Path,
        now: u64,
    ) -> [(u64, u64); 15] {
        let mut sums = [(0u64, 0u64); 15];
        // Counted ancestors, shallowest first, with their kinds.
        let mut counted: Vec<(&Path, Kind)> = Vec::new();
        let mut by_depth: Vec<&Item> = items.iter().collect();
        by_depth.sort_by_key(|item| item.path.components().count());
        for item in by_depth {
            if !self.matches(item, scope, root, now, true) {
                continue;
            }
            let covered = counted.iter().any(|(parent, parent_kind)| {
                item.path.starts_with(parent)
                    && (self.categories == 0
                        || *parent_kind == item.kind
                        || self.kind_selected(*parent_kind))
            });
            if covered {
                continue;
            }
            counted.push((&item.path, item.kind));
            let sum = &mut sums[item.kind.index()];
            sum.0 += item.bytes;
            sum.1 += 1;
        }
        sums
    }

    /// Total bytes of matched items at or under `under`, for weighting
    /// tiles when only matches are shown. Nested matched items count
    /// once, under their topmost matched ancestor at or under
    /// `under`, so a cache and a folder inside it never double the
    /// tile's weight.
    pub fn matched_bytes_under(
        &self,
        items: &[Item],
        scope: &Path,
        root: &Path,
        under: &Path,
        now: u64,
    ) -> u64 {
        let mut matched: Vec<&Item> = self
            .matched_items(items, scope, root, now)
            .into_iter()
            .filter(|item| item.path.starts_with(under))
            .collect();
        // `matched_items` already drops covered items; dedup again
        // here so the total is correct even if that ever changes,
        // judging containment shallowest-first.
        matched.sort_by_key(|item| item.path.components().count());
        let mut counted: Vec<&Path> = Vec::new();
        let mut total: u64 = 0;
        for item in matched {
            if counted.iter().any(|parent| item.path.starts_with(parent)) {
                continue;
            }
            counted.push(&item.path);
            total += item.bytes;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NOW: u64 = 1_800_000_000;

    fn item(path: &str, kind: Kind, bytes: u64, age_days: u64) -> Item {
        let path = PathBuf::from(path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Item {
            path,
            name,
            kind,
            bytes,
            newest: NOW - age_days * SECONDS_PER_DAY,
            touched: NOW - age_days * SECONDS_PER_DAY,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: Default::default(),
        }
    }

    fn scope() -> PathBuf {
        PathBuf::from("/home/u")
    }

    #[test]
    fn query_terms_are_anded() {
        let it = item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0);
        let mut f = Filter {
            query: "app node".to_string(),
            ..Filter::default()
        };
        assert!(f.item_matches(&it, &scope(), &scope(), NOW));
        f.query = "app rust".to_string();
        assert!(!f.item_matches(&it, &scope(), &scope(), NOW));
        // Case and extra whitespace do not matter.
        f.query = "  APP   Node_Modules ".to_string();
        assert!(f.item_matches(&it, &scope(), &scope(), NOW));
    }

    #[test]
    fn query_searches_below_the_scan_root() {
        // Scope is a focused subfolder; the haystack is still taken
        // below the scan root, so "dev" (between root and scope)
        // matches but the root's own components ("home", "u") do not.
        let it = item("/home/u/dev/app/node_modules", Kind::Node, 5_000_000, 0);
        let dev = PathBuf::from("/home/u/dev");
        let mut f = Filter {
            query: "dev app".to_string(),
            ..Filter::default()
        };
        assert!(f.item_matches(&it, &dev, &scope(), NOW));
        f.query = "home".to_string();
        assert!(!f.item_matches(&it, &dev, &scope(), NOW));
        // Terms are substrings upstream (`path.contains(term)` in
        // `disk.blood`), so a bare "u" would match inside
        // "node_modules"; the root component as a path segment,
        // "/u", is what must not match below the root.
        f.query = "/u dev".to_string();
        assert!(!f.item_matches(&it, &dev, &scope(), NOW));
        // The leading slash of `Disk.below` is searchable.
        f.query = "/dev app".to_string();
        assert!(f.item_matches(&it, &dev, &scope(), NOW));
        // Inspect-only items search below the root too: the root's
        // own components match nothing for them either.
        let mut managed = it.clone();
        managed.inspect_only = true;
        f.query = "home".to_string();
        assert!(!f.item_matches(&managed, &dev, &scope(), NOW));
        f.query = "dev app".to_string();
        assert!(f.item_matches(&managed, &dev, &scope(), NOW));
    }

    #[test]
    fn query_searches_the_kind_label() {
        // Neither "rust" nor "builds" appears in the path; the label
        // "Rust builds" supplies both terms.
        let it = item("/home/u/proj/target", Kind::Rust, 5_000_000, 0);
        let f = Filter {
            query: "rust builds".to_string(),
            ..Filter::default()
        };
        assert!(f.item_matches(&it, &scope(), &scope(), NOW));
    }

    #[test]
    fn size_threshold_boundary() {
        let f = Filter {
            size_idx: 1, // 10 MB
            ..Filter::default()
        };
        let exact = item("/home/u/a/node_modules", Kind::Node, 10_000_000, 0);
        let under = item("/home/u/b/node_modules", Kind::Node, 9_999_999, 0);
        assert!(f.item_matches(&exact, &scope(), &scope(), NOW));
        assert!(!f.item_matches(&under, &scope(), &scope(), NOW));
        // Zero bytes never match, even at "Any".
        let empty = item("/home/u/c/node_modules", Kind::Node, 0, 0);
        assert!(!Filter::default().item_matches(&empty, &scope(), &scope(), NOW));
    }

    #[test]
    fn age_threshold_boundary() {
        let f = Filter {
            age_idx: 1, // 30 days
            ..Filter::default()
        };
        let exact = item("/home/u/a/target", Kind::Rust, 5_000_000, 30);
        let younger = item("/home/u/b/target", Kind::Rust, 5_000_000, 29);
        assert!(f.item_matches(&exact, &scope(), &scope(), NOW));
        assert!(!f.item_matches(&younger, &scope(), &scope(), NOW));
        // A future timestamp is age 0, not a huge age.
        let mut future = item("/home/u/c/target", Kind::Rust, 5_000_000, 0);
        future.newest = NOW + SECONDS_PER_DAY;
        future.touched = NOW + SECONDS_PER_DAY;
        assert!(!f.item_matches(&future, &scope(), &scope(), NOW));
    }

    #[test]
    fn category_mask() {
        let node = item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0);
        let rust = item("/home/u/proj/target", Kind::Rust, 5_000_000, 0);
        let mut f = Filter::default();
        assert!(f.item_matches(&node, &scope(), &scope(), NOW));
        assert!(f.item_matches(&rust, &scope(), &scope(), NOW));
        f.toggle_kind(Kind::Node);
        assert!(f.kind_selected(Kind::Node));
        assert!(!f.kind_selected(Kind::Rust));
        assert!(f.item_matches(&node, &scope(), &scope(), NOW));
        assert!(!f.item_matches(&rust, &scope(), &scope(), NOW));
        f.toggle_kind(Kind::Node);
        assert_eq!(f.categories, 0);
        assert!(f.item_matches(&rust, &scope(), &scope(), NOW));
    }

    #[test]
    fn scope_excludes_outside_items() {
        let inside = item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0);
        let outside = item("/home/other/app/node_modules", Kind::Node, 5_000_000, 0);
        // A sibling sharing a name prefix is not under the scope.
        let sibling = item("/home/u2/app/node_modules", Kind::Node, 5_000_000, 0);
        let f = Filter::default();
        assert!(f.item_matches(&inside, &scope(), &scope(), NOW));
        assert!(!f.item_matches(&outside, &scope(), &scope(), NOW));
        assert!(!f.item_matches(&sibling, &scope(), &scope(), NOW));
        // The scope folder itself counts as under itself.
        let at_scope = item("/home/u", Kind::Caches, 5_000_000, 0);
        assert!(f.item_matches(&at_scope, &scope(), &scope(), NOW));
    }

    #[test]
    fn category_sums_ignore_the_mask() {
        let items = vec![
            item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0),
            item("/home/u/web/node_modules", Kind::Node, 3_000_000, 0),
            item("/home/u/proj/target", Kind::Rust, 7_000_000, 0),
            item("/home/other/proj/target", Kind::Rust, 9_000_000, 0),
        ];
        let mut f = Filter::default();
        f.toggle_kind(Kind::Node);
        let sums = f.category_sums(&items, &scope(), &scope(), NOW);
        assert_eq!(sums[Kind::Node.index()], (8_000_000, 2));
        // Rust totals survive the Node-only mask, but not the scope.
        assert_eq!(sums[Kind::Rust.index()], (7_000_000, 1));
        // matched_items does apply the mask, preserving input order.
        let matched = f.matched_items(&items, &scope(), &scope(), NOW);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].bytes, 5_000_000);
        assert_eq!(matched[1].bytes, 3_000_000);
    }

    #[test]
    fn matched_bytes_under_sums_only_that_subtree() {
        let items = vec![
            item("/home/u/dev/app/node_modules", Kind::Node, 5_000_000, 0),
            item("/home/u/dev/proj/target", Kind::Rust, 7_000_000, 0),
            item("/home/u/docs/node_modules", Kind::Node, 3_000_000, 0),
        ];
        let f = Filter::default();
        let dev = PathBuf::from("/home/u/dev");
        assert_eq!(
            f.matched_bytes_under(&items, &scope(), &scope(), &dev, NOW),
            12_000_000
        );
        assert_eq!(
            f.matched_bytes_under(&items, &scope(), &scope(), &scope(), NOW),
            15_000_000
        );
    }

    #[test]
    fn trees_mode_hides_bloat_and_covers_nested_worktrees() {
        let items = vec![
            item("/home/u/wt", Kind::Tree, 9_000_000, 0),
            item("/home/u/wt/inner", Kind::Tree, 3_000_000, 0),
            item("/home/u/other-wt", Kind::Tree, 5_000_000, 0),
            item("/home/u/app/node_modules", Kind::Node, 7_000_000, 0),
        ];
        // Normal mode never shows worktrees.
        let normal = Filter::default();
        let matched = normal.matched_items(&items, &scope(), &scope(), NOW);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].kind, Kind::Node);
        // Trees mode shows only worktrees, nested one covered.
        let trees = Filter {
            trees: true,
            ..Filter::default()
        };
        assert!(trees.active());
        let matched = trees.matched_items(&items, &scope(), &scope(), NOW);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].path, PathBuf::from("/home/u/wt"));
        let sums = trees.category_sums(&items, &scope(), &scope(), NOW);
        assert_eq!(sums[Kind::Tree.index()], (14_000_000, 2));
        assert_eq!(sums[Kind::Node.index()], (0, 0));
    }

    #[test]
    fn active_and_reset() {
        let mut f = Filter::default();
        assert!(!f.active());
        f.query = "x".to_string();
        assert!(f.active());
        f.reset();
        assert!(!f.active());
        assert_eq!(f, Filter::default());
        f.size_idx = 2;
        assert!(f.active());
    }

    fn node(path: &str, newest: u64, children: Vec<Node>) -> Node {
        let path = PathBuf::from(path);
        Node {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
            bytes: 0,
            files: 0,
            denied: false,
            incomplete: false,
            protected: false,
            modified: newest,
            newest,
            category: None,
            contains_checkout: false,
            identity: Default::default(),
            marks: 0,
            is_project: true,
            cache_tag: false,
            linked: false,
            gitdir: None,
            inspect_only: false,
            managed_data: false,
            contains_managed: false,
            configured: false,
            children,
            loose: Vec::new(),
        }
    }

    /// B12: an in-project item's touched time is the later of its
    /// own newest and its project folder's newest, so the age filter
    /// sees the project as recently used; other kinds keep their own.
    #[test]
    fn apply_touched_uses_parent_newest_for_in_project_items() {
        let recent = NOW - SECONDS_PER_DAY;
        let old = NOW - 400 * SECONDS_PER_DAY;
        // Project edited yesterday, its node_modules a year old; a
        // cache with the same ages is not in a project.
        let tree = node(
            "/home/u",
            recent,
            vec![
                node(
                    "/home/u/app",
                    recent,
                    vec![node("/home/u/app/node_modules", old, Vec::new())],
                ),
                node(
                    "/home/u/.cache",
                    recent,
                    vec![node("/home/u/.cache/tool", old, Vec::new())],
                ),
            ],
        );
        let mut items = vec![
            item("/home/u/app/node_modules", Kind::Node, 5_000_000, 400),
            item("/home/u/.cache/tool", Kind::Caches, 5_000_000, 400),
            item("/home/u/elsewhere/target", Kind::Rust, 5_000_000, 400),
        ];
        apply_touched(&mut items, &tree);
        assert_eq!(items[0].touched, recent, "in-project: parent wins");
        assert_eq!(items[1].touched, old, "not in-project: own newest");
        assert_eq!(items[2].touched, old, "parent not in tree: unchanged");
        // `newest` stays each folder's own last change.
        assert!(items.iter().all(|item| item.newest == old));
        // The age filter now treats the node_modules as fresh.
        let f = Filter {
            age_idx: 1, // 30 days
            ..Filter::default()
        };
        assert!(!f.item_matches(&items[0], &scope(), &scope(), NOW));
        assert!(f.item_matches(&items[1], &scope(), &scope(), NOW));
        // Re-applying never lowers the touched time.
        apply_touched(&mut items, &tree);
        assert_eq!(items[0].touched, recent);
    }

    /// B15: nested matched items count once in matched_bytes_under,
    /// under their topmost matched ancestor.
    #[test]
    fn matched_bytes_under_dedups_nested_items() {
        let items = vec![
            item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0),
            item(
                "/home/u/app/node_modules/pkg/node_modules",
                Kind::Node,
                2_000_000,
                0,
            ),
            item("/home/u/proj/target", Kind::Rust, 7_000_000, 0),
        ];
        let f = Filter::default();
        assert_eq!(
            f.matched_bytes_under(&items, &scope(), &scope(), &scope(), NOW),
            12_000_000,
            "the nested 2 MB is already inside the outer 5 MB"
        );
        // The matched list itself also hides the covered item.
        let matched = f.matched_items(&items, &scope(), &scope(), NOW);
        assert_eq!(matched.len(), 2);
        // Equal-sized descendant listed first is still covered.
        let mut reordered = items.clone();
        reordered[0].bytes = 2_000_000;
        reordered.swap(0, 1);
        assert_eq!(
            f.matched_bytes_under(&reordered, &scope(), &scope(), &scope(), NOW),
            9_000_000
        );
    }

    /// B16: the query splits on spaces only, and category sums cover
    /// a nested item only when the covering kind is selected.
    #[test]
    fn query_splits_on_space_only_and_sums_cover_mask_aware() {
        let it = item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0);
        let mut f = Filter {
            query: "app\tnode".to_string(),
            ..Filter::default()
        };
        // A tab is not a term separator in Blood: the whole
        // "app\tnode" term appears nowhere in the haystack.
        assert!(!f.item_matches(&it, &scope(), &scope(), NOW));
        f.query = "app node".to_string();
        assert!(f.item_matches(&it, &scope(), &scope(), NOW));

        // A Rust target nested inside a Node cache.
        let items = vec![
            item("/home/u/app/node_modules", Kind::Node, 5_000_000, 0),
            item(
                "/home/u/app/node_modules/tool/target",
                Kind::Rust,
                2_000_000,
                0,
            ),
        ];
        // Empty mask: everything selected, nested item covered.
        let sums = Filter::default().category_sums(&items, &scope(), &scope(), NOW);
        assert_eq!(sums[Kind::Node.index()], (5_000_000, 1));
        assert_eq!(sums[Kind::Rust.index()], (0, 0));
        // Covering kind selected: still covered.
        let mut f = Filter::default();
        f.toggle_kind(Kind::Node);
        let sums = f.category_sums(&items, &scope(), &scope(), NOW);
        assert_eq!(sums[Kind::Rust.index()], (0, 0));
        // Only the nested kind selected: it counts toward its kind,
        // and the covering total is still reported for the mask UI.
        let mut f = Filter::default();
        f.toggle_kind(Kind::Rust);
        let sums = f.category_sums(&items, &scope(), &scope(), NOW);
        assert_eq!(sums[Kind::Node.index()], (5_000_000, 1));
        assert_eq!(sums[Kind::Rust.index()], (2_000_000, 1));
    }
}
