//! Search and range filtering over bloat items, ported from upstream
//! `Disk.measure` in `disk.blood` plus the `AGES` table in `app.blood`
//! and the range labels in `look.blood`.
//!
//! Semantics kept from upstream:
//! - zero-byte items never match;
//! - size and age are minimums, compared against the indexed tables;
//! - the query is split into terms and every term must appear in the
//!   lowercased `"<path> <kind label>"` text, where the path is the
//!   part below the scan root (upstream `Disk.below`), so searching
//!   for a component of the root itself matches nothing; inspect-only
//!   items are the exception and search their full path, as upstream;
//! - an empty category mask matches every kind;
//! - category totals ignore the category mask, so the user can add
//!   another category after selecting the first.
//!
//! Worktrees mode (`Filters.trees`) hides every non-`Tree` item and
//! vice versa, and a worktree nested inside another matched worktree
//! is covered by it (upstream `Disk.covered`).

use std::path::Path;

use super::classify::Kind;
use super::scan::Item;

/// Minimum item size per size-filter step, upstream `MIN_BYTES`.
pub const MIN_BYTES: [u64; 5] = [0, 10_000_000, 100_000_000, 1_000_000_000, 5_000_000_000];

/// Size-filter labels, upstream `SIZE_LABELS` in `look.blood`.
pub const SIZE_LABELS: [&str; 5] = ["Any", "10 MB", "100 MB", "1 GB", "5 GB"];

/// Minimum days since last change per age-filter step, upstream `AGES`.
pub const AGES_DAYS: [u64; 5] = [0, 30, 90, 180, 365];

/// Age-filter labels, upstream `AGE_LABELS` in `look.blood`.
pub const AGE_LABELS: [&str; 5] = ["Any", "1 mo", "3 mo", "6 mo", "1 yr"];

const SECONDS_PER_DAY: u64 = 86_400;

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
        let age_days = now.saturating_sub(item.newest) / SECONDS_PER_DAY;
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
        // root's own components never match; an inspect-only item
        // (a managed tree, possibly outside the root's naming) keeps
        // its full path. An item not under the root at all also
        // falls back to the full path rather than matching nothing.
        // `Disk.below` keeps the leading slash (`/dev/app/...`), so
        // the stripped path gets it back: searching `/dev` matches,
        // searching `/home` (a root component) does not.
        let shown = if item.inspect_only {
            item.path.display().to_string()
        } else {
            match item.path.strip_prefix(root) {
                Ok(below) => format!("/{}", below.display()),
                Err(_) => item.path.display().to_string(),
            }
        };
        let haystack = format!("{} {}", shown, item.kind.label()).to_lowercase();
        query.split_whitespace().all(|term| haystack.contains(term))
    }

    /// The items passing the filter under `scope`, in input order
    /// (upstream keeps the size order `Disk.sort` established).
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
        if !self.trees {
            return matched;
        }
        // The size order puts a containing worktree ahead of its
        // children; covered worktrees are not listed twice.
        let mut kept: Vec<&Item> = Vec::new();
        for item in matched {
            if !kept
                .iter()
                .any(|parent| item.path.starts_with(&parent.path))
            {
                kept.push(item);
            }
        }
        kept
    }

    /// Bytes and count per kind index under `scope`, respecting query,
    /// size and age but ignoring the category mask (upstream
    /// `Disk.measure` fills `sums` before applying the mask).
    pub fn category_sums(
        &self,
        items: &[Item],
        scope: &Path,
        root: &Path,
        now: u64,
    ) -> [(u64, u64); 15] {
        let mut sums = [(0u64, 0u64); 15];
        let mut counted_trees: Vec<&Path> = Vec::new();
        for item in items {
            if self.trees
                && item.kind == Kind::Tree
                && counted_trees
                    .iter()
                    .any(|parent| item.path.starts_with(parent))
            {
                continue;
            }
            if self.matches(item, scope, root, now, true) {
                if item.kind == Kind::Tree {
                    counted_trees.push(&item.path);
                }
                let sum = &mut sums[item.kind.index()];
                sum.0 += item.bytes;
                sum.1 += 1;
            }
        }
        sums
    }

    /// Total bytes of matched items at or under `under`, for weighting
    /// tiles when only matches are shown.
    pub fn matched_bytes_under(
        &self,
        items: &[Item],
        scope: &Path,
        root: &Path,
        under: &Path,
        now: u64,
    ) -> u64 {
        self.matched_items(items, scope, root, now)
            .iter()
            .filter(|item| item.path.starts_with(under))
            .map(|item| item.bytes)
            .sum()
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
        // Inspect-only items search the full path, as upstream.
        let mut managed = it.clone();
        managed.inspect_only = true;
        f.query = "home".to_string();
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
}
