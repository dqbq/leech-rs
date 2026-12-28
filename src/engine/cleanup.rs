//! Cleanup-list state: result ordering, multi-selection and paging.
//! Pure state only; nothing here deletes or moves anything.
//!
//! Ordering follows upstream: items are size-ordered largest first
//! (`Disk.sort` in `disk.blood`), and the oldest-first view re-sorts
//! by last change with the size order as the tiebreak
//! (`App.collect_results` in `app.blood`). Paging mirrors the results
//! pager: a page index past the end shows the last page.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::scan::Item;

/// Result list ordering, toggled by the sort button.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Largest,
    Oldest,
}

impl SortOrder {
    pub fn toggle(self) -> SortOrder {
        match self {
            SortOrder::Largest => SortOrder::Oldest,
            SortOrder::Oldest => SortOrder::Largest,
        }
    }

    /// Button text, upstream `look.blood` minus its arrow glyph.
    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Largest => "Largest first",
            SortOrder::Oldest => "Oldest first",
        }
    }
}

/// Sort matched items in place. Largest: bytes descending. Oldest:
/// touched time ascending (`newest`, stamped by
/// `super::filter::apply_touched` so an in-project item ages with its
/// project), larger first among equals (upstream breaks ties by
/// position in the size order, which is the same thing). The sort is
/// stable, so remaining ties keep input order.
pub fn sort_items(items: &mut [&Item], order: SortOrder) {
    match order {
        SortOrder::Largest => items.sort_by_key(|item| std::cmp::Reverse(item.bytes)),
        SortOrder::Oldest => {
            items.sort_by_key(|item| (item.newest, std::cmp::Reverse(item.bytes)));
        }
    }
}

/// Paths the user has checked for cleanup, across pages and filters.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    paths: HashSet<PathBuf>,
}

impl Selection {
    /// Check or uncheck `path`; returns whether it is now selected.
    pub fn toggle(&mut self, path: &Path) -> bool {
        if self.paths.remove(path) {
            false
        } else {
            self.paths.insert(path.to_path_buf());
            true
        }
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
    }

    pub fn clear(&mut self) {
        self.paths.clear();
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Bytes the selection would free, counting only items still
    /// present in `items`. A selected item nested inside another
    /// selected item counts once, under its topmost selected
    /// ancestor: moving the ancestor already frees the descendant's
    /// bytes, so adding both would overstate the total (and the
    /// move itself refuses such an overlapping selection).
    pub fn total_bytes(&self, items: &[Item]) -> u64 {
        let mut selected = self.selected_items(items);
        selected.sort_by_key(|item| item.path.components().count());
        let mut counted: Vec<&Path> = Vec::new();
        let mut total: u64 = 0;
        for item in selected {
            if counted.iter().any(|parent| item.path.starts_with(parent)) {
                continue;
            }
            counted.push(&item.path);
            total += item.bytes;
        }
        total
    }

    /// The selected items among `items`, in `items` order.
    pub fn selected_items<'a>(&self, items: &'a [Item]) -> Vec<&'a Item> {
        items
            .iter()
            .filter(|item| self.paths.contains(&item.path))
            .collect()
    }

    /// Drop selected paths that no longer exist among `items`
    /// (after a rescan or a drain).
    pub fn retain_existing(&mut self, items: &[Item]) {
        let existing: HashSet<&Path> = items.iter().map(|item| item.path.as_path()).collect();
        self.paths.retain(|path| existing.contains(path.as_path()));
    }
}

/// Number of pages for `total` rows; 0 when there is nothing to show
/// or the page size is 0.
pub fn page_count(total: usize, per_page: usize) -> usize {
    if per_page == 0 {
        0
    } else {
        total.div_ceil(per_page)
    }
}

/// The rows on `page`, clamped to the last page when `page` is past
/// the end. Empty when there are no rows or `per_page` is 0.
#[allow(dead_code)]
pub fn page_slice<T>(items: &[T], page: usize, per_page: usize) -> &[T] {
    let pages = page_count(items.len(), per_page);
    if pages == 0 {
        return &items[..0];
    }
    let page = page.min(pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(items.len());
    &items[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::classify::Kind;

    fn item(path: &str, bytes: u64, newest: u64) -> Item {
        let path = PathBuf::from(path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Item {
            path,
            name,
            kind: Kind::Node,
            bytes,
            newest,
            touched: newest,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: Default::default(),
        }
    }

    fn sample() -> Vec<Item> {
        vec![
            item("/home/u/a/node_modules", 5_000_000, 300),
            item("/home/u/b/node_modules", 9_000_000, 100),
            item("/home/u/c/node_modules", 9_000_000, 200),
            item("/home/u/d/node_modules", 1_000_000, 100),
            item("/home/u/e/node_modules", 3_000_000, 400),
        ]
    }

    fn paths<'a>(items: &[&'a Item]) -> Vec<&'a str> {
        items
            .iter()
            .map(|item| item.path.to_str().unwrap_or_default())
            .collect()
    }

    #[test]
    fn sort_orders() {
        let items = sample();
        let mut refs: Vec<&Item> = items.iter().collect();
        sort_items(&mut refs, SortOrder::Largest);
        // Equal sizes keep input order (stable sort).
        assert_eq!(
            paths(&refs),
            [
                "/home/u/b/node_modules",
                "/home/u/c/node_modules",
                "/home/u/a/node_modules",
                "/home/u/e/node_modules",
                "/home/u/d/node_modules",
            ]
        );
        sort_items(&mut refs, SortOrder::Oldest);
        // Oldest first; among the two touched at 100, larger first.
        assert_eq!(
            paths(&refs),
            [
                "/home/u/b/node_modules",
                "/home/u/d/node_modules",
                "/home/u/c/node_modules",
                "/home/u/a/node_modules",
                "/home/u/e/node_modules",
            ]
        );
        assert_eq!(SortOrder::Largest.toggle(), SortOrder::Oldest);
        assert_eq!(SortOrder::Oldest.toggle(), SortOrder::Largest);
        assert_eq!(SortOrder::Largest.label(), "Largest first");
        assert_eq!(SortOrder::Oldest.label(), "Oldest first");
        assert_eq!(SortOrder::default(), SortOrder::Largest);
    }

    #[test]
    fn selection_spans_pages() {
        let items = sample();
        let mut refs: Vec<&Item> = items.iter().collect();
        sort_items(&mut refs, SortOrder::Largest);
        let mut selection = Selection::default();
        assert!(selection.is_empty());
        // Check one row on page 1 and one on page 2 (2 per page).
        let first = page_slice(&refs, 0, 2);
        let second = page_slice(&refs, 1, 2);
        assert!(selection.toggle(&first[0].path)); // b, 9 MB
        assert!(selection.toggle(&second[1].path)); // e, 3 MB
        assert_eq!(selection.len(), 2);
        assert!(selection.contains(Path::new("/home/u/b/node_modules")));
        assert_eq!(selection.total_bytes(&items), 12_000_000);
        // Selected items come back in items order, not check order.
        let chosen = selection.selected_items(&items);
        assert_eq!(
            paths(&chosen),
            ["/home/u/b/node_modules", "/home/u/e/node_modules"]
        );
        // Toggling again unchecks.
        assert!(!selection.toggle(Path::new("/home/u/b/node_modules")));
        assert_eq!(selection.total_bytes(&items), 3_000_000);
        selection.clear();
        assert!(selection.is_empty());
        assert_eq!(selection.total_bytes(&items), 0);
    }

    #[test]
    fn paging_clamps() {
        let rows: Vec<u32> = (0..7).collect();
        assert_eq!(page_count(7, 3), 3);
        assert_eq!(page_count(6, 3), 2);
        assert_eq!(page_count(0, 3), 0);
        assert_eq!(page_count(7, 0), 0);
        assert_eq!(page_slice(&rows, 0, 3), [0, 1, 2]);
        assert_eq!(page_slice(&rows, 2, 3), [6]);
        // Past the end clamps to the last page.
        assert_eq!(page_slice(&rows, 99, 3), [6]);
        assert!(page_slice(&rows, 0, 0).is_empty());
        let none: Vec<u32> = Vec::new();
        assert!(page_slice(&none, 5, 3).is_empty());
    }

    #[test]
    fn retain_existing_drops_gone_paths() {
        let items = sample();
        let mut selection = Selection::default();
        selection.toggle(Path::new("/home/u/a/node_modules"));
        selection.toggle(Path::new("/home/u/c/node_modules"));
        selection.toggle(Path::new("/home/u/gone/node_modules"));
        assert_eq!(selection.len(), 3);
        // total_bytes already ignores the path with no item.
        assert_eq!(selection.total_bytes(&items), 14_000_000);
        selection.retain_existing(&items);
        assert_eq!(selection.len(), 2);
        assert!(!selection.contains(Path::new("/home/u/gone/node_modules")));
        // After a rescan without c, only a survives.
        let rescanned: Vec<Item> = items
            .into_iter()
            .filter(|item| item.path != Path::new("/home/u/c/node_modules"))
            .collect();
        selection.retain_existing(&rescanned);
        assert_eq!(selection.len(), 1);
        assert!(selection.contains(Path::new("/home/u/a/node_modules")));
    }

    #[test]
    fn total_bytes_dedups_nested_selection() {
        let items = vec![
            item("/home/u/app/node_modules", 5_000_000, 100),
            item("/home/u/app/node_modules/pkg/node_modules", 2_000_000, 100),
            item("/home/u/proj/target", 7_000_000, 100),
        ];
        let mut selection = Selection::default();
        for it in &items {
            selection.toggle(&it.path);
        }
        // The nested 2 MB is already inside the outer 5 MB.
        assert_eq!(selection.total_bytes(&items), 12_000_000);
    }
}
