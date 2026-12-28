//! Naming and describing the thing under the pointer, ported from
//! upstream `title` and the `VAGUE` list in `look.blood`.
//!
//! Upstream title rules, in path terms (`root` is the scan root, the
//! node upstream calls 0):
//! - a kind that does not live in a project, or a folder with a vague
//!   name, is titled by walking up past vague names to the owner: the
//!   walk stops at a child of the root, never reaching the root;
//! - `Pods` is the exception: although Xcode is not an in-project
//!   kind, a `Pods` folder takes its project's title;
//! - an in-project kind takes the project folder's name, prefixed
//!   with the grandparent (`dev/app`) when the project is nested
//!   below the root; an item directly under the root takes the
//!   root's own name;
//! - a configured Cargo target keeps its own name: it may be shared
//!   between projects, so no single project owns its title;
//! - the scan root itself is titled by its own name.

use std::path::{Path, PathBuf};

use super::classify::Kind;
use super::scan::{Item, Node};

/// Names that many tools use, so they say nothing about whose folder
/// it is. Upstream `VAGUE` in `look.blood`, verbatim.
const VAGUE: [&str; 16] = [
    "Cache_Data",
    "Code Cache",
    "GPUCache",
    "CachedData",
    "CacheStorage",
    "Cache",
    "Caches",
    "Service Worker",
    "Default",
    "caches",
    "cache",
    "store",
    "mod",
    "pkg",
    "registry",
    "repository",
];

const SECONDS_PER_DAY: u64 = 86_400;

fn vague(name: &str) -> bool {
    VAGUE.contains(&name)
}

/// Last path component, or the whole path when there is none
/// (upstream `Disk.name` for the root).
fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// What to call an item in a list: the tool or app that owns a cache,
/// the project for a build folder, else the folder itself. A
/// configured target is titled by its own name, never a project's.
pub fn item_title(item: &Item, root: &Path) -> String {
    if item.configured {
        return name_of(&item.path);
    }
    title_for(item.kind, &item.path, root)
}

fn title_for(kind: Kind, path: &Path, root: &Path) -> String {
    if path == root {
        return name_of(root);
    }
    let name = name_of(path);
    if (!kind.in_project() && name != "Pods") || vague(&name) {
        let mut at = path;
        while vague(&name_of(at)) {
            match at.parent() {
                // Upstream stops when the parent is the root node,
                // so the title is at highest a child of the root.
                Some(parent) if parent != root => at = parent,
                _ => break,
            }
        }
        return name_of(at);
    }
    match path.parent() {
        None => name,
        Some(parent) if parent == root => name_of(root),
        Some(parent) => match parent.parent() {
            Some(grand) if grand != root => format!("{}/{}", name_of(grand), name_of(parent)),
            _ => name_of(parent),
        },
    }
}

/// Everything the detail panel shows for one selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspect {
    pub title: String,
    pub kind_label: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub age_days: u64,
    pub remedy: String,
    pub is_dir: bool,
    /// Review-only badge: managed tree, linked worktree, configured
    /// target. Empty for ordinary items.
    pub status: String,
}

fn age_days(now: u64, touched: u64) -> u64 {
    now.saturating_sub(touched) / SECONDS_PER_DAY
}

/// Describe a bloat item.
pub fn inspect_item(item: &Item, root: &Path, now: u64) -> Inspect {
    inspect_item_filtered(item, root, now, true)
}

/// [`inspect_item`] with the item's standing under the current
/// filters: an item the filters exclude says so in its remedy
/// ("Outside the current filters") instead of describing how it
/// would come back, since it is not in the cleanup list at all. The
/// status badge still names a managed, worktree, or configured item.
/// Age is measured from the item's touched time (`newest`, stamped
/// by `super::filter::apply_touched`).
pub fn inspect_item_filtered(item: &Item, root: &Path, now: u64, matched: bool) -> Inspect {
    let (status, remedy) = if !matched {
        let status = if item.inspect_only {
            "Managed · review only"
        } else if item.kind == Kind::Tree {
            "Linked worktree · review only"
        } else if item.configured {
            "Configured Cargo target"
        } else {
            ""
        };
        (
            status.to_string(),
            "Outside the current filters".to_string(),
        )
    } else if item.inspect_only {
        (
            "Managed · review only".to_string(),
            "Use the package manager for cleanup".to_string(),
        )
    } else if item.kind == Kind::Tree {
        (
            "Linked worktree · review only".to_string(),
            "Review only · no files will move".to_string(),
        )
    } else if item.configured {
        (
            "Configured Cargo target".to_string(),
            "Configured Cargo target · may be shared".to_string(),
        )
    } else {
        (String::new(), item.kind.remedy().to_string())
    };
    Inspect {
        title: item_title(item, root),
        kind_label: item.kind.label().to_string(),
        path: item.path.clone(),
        bytes: item.bytes,
        age_days: age_days(now, item.newest),
        remedy,
        is_dir: true,
        status,
    }
}

/// Describe a tree node: its category when it is bloat, else a plain
/// folder titled by its own name.
pub fn inspect_node(node: &Node, root: &Path, now: u64) -> Inspect {
    inspect_node_filtered(node, root, now, true)
}

/// [`inspect_node`] with the node's standing under the current
/// filters, as in [`inspect_item_filtered`]: an unmatched bloat node
/// carries the "Outside the current filters" remedy. A configured
/// target node is titled by its own name, and the scan root node by
/// the root's name, whatever name the scan recorded for it.
pub fn inspect_node_filtered(node: &Node, root: &Path, now: u64, matched: bool) -> Inspect {
    let (title, kind_label, remedy, status) = if node.inspect_only {
        (
            node.name.clone(),
            Kind::Packages.label().to_string(),
            "Use the package manager for cleanup".to_string(),
            "Managed · review only".to_string(),
        )
    } else if node.linked {
        (
            node.name.clone(),
            Kind::Tree.label().to_string(),
            "Review only · no files will move".to_string(),
            "Linked worktree · review only".to_string(),
        )
    } else if node.managed_data {
        (
            node.name.clone(),
            "Folder".to_string(),
            "Use the package manager for cleanup".to_string(),
            "Managed · review only".to_string(),
        )
    } else if node.configured {
        (
            name_of(&node.path),
            node.category
                .map(|kind| kind.label().to_string())
                .unwrap_or_else(|| "Folder".to_string()),
            "Configured Cargo target · may be shared".to_string(),
            "Configured Cargo target".to_string(),
        )
    } else {
        match node.category {
            Some(kind) => (
                title_for(kind, &node.path, root),
                kind.label().to_string(),
                kind.remedy().to_string(),
                String::new(),
            ),
            None => (
                node.name.clone(),
                "Folder".to_string(),
                String::new(),
                String::new(),
            ),
        }
    };
    let remedy = if !matched && node.category.is_some() {
        "Outside the current filters".to_string()
    } else {
        remedy
    };
    let title = if node.path == root {
        name_of(root)
    } else {
        title
    };
    Inspect {
        title,
        kind_label,
        path: node.path.clone(),
        bytes: node.bytes,
        age_days: age_days(now, node.newest),
        remedy,
        is_dir: true,
        status,
    }
}

/// Describe a loose file: one large file with its own tile, not a
/// folder of bloat.
pub fn inspect_file(name: &str, path: &Path, bytes: u64, modified: u64, now: u64) -> Inspect {
    Inspect {
        title: name.to_string(),
        kind_label: "One large file".to_string(),
        path: path.to_path_buf(),
        bytes,
        age_days: age_days(now, modified),
        remedy: String::new(),
        is_dir: false,
        status: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn root() -> PathBuf {
        PathBuf::from("/home/u")
    }

    fn item(path: &str, kind: Kind) -> Item {
        let path = PathBuf::from(path);
        Item {
            name: name_of(&path),
            path,
            kind,
            bytes: 5_000_000,
            newest: NOW - 40 * SECONDS_PER_DAY,
            touched: NOW - 40 * SECONDS_PER_DAY,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: Default::default(),
        }
    }

    #[test]
    fn node_modules_takes_the_project_title() {
        // Nested project: grandparent/parent.
        let nested = item("/home/u/dev/app/node_modules", Kind::Node);
        assert_eq!(item_title(&nested, &root()), "dev/app");
        // Project directly under the root: just the project name.
        let shallow = item("/home/u/app/node_modules", Kind::Node);
        assert_eq!(item_title(&shallow, &root()), "app");
    }

    #[test]
    fn vague_cache_chain_walks_to_the_owner() {
        let cache = item("/home/u/.cache/mozilla/Cache_Data", Kind::Caches);
        assert_eq!(item_title(&cache, &root()), "mozilla");
        // Two vague names in a row are both skipped.
        let chain = item("/home/u/app/Caches/Cache", Kind::Caches);
        assert_eq!(item_title(&chain, &root()), "app");
        // The walk stops at a child of the root, even if still vague.
        let top = item("/home/u/Caches/Cache", Kind::Caches);
        assert_eq!(item_title(&top, &root()), "Caches");
        // A vague name on an in-project kind also walks up.
        let store = item("/home/u/dev/app/store", Kind::Node);
        assert_eq!(item_title(&store, &root()), "app");
    }

    #[test]
    fn pods_takes_the_project_title() {
        // Xcode is not in-project, but Pods is named after its project.
        let pods = item("/home/u/dev/app/Pods", Kind::Xcode);
        assert_eq!(item_title(&pods, &root()), "dev/app");
        // Other Xcode folders keep their own name.
        let derived = item("/home/u/Library/Developer/Xcode/DerivedData", Kind::Xcode);
        assert_eq!(item_title(&derived, &root()), "DerivedData");
    }

    #[test]
    fn item_directly_under_root() {
        // In-project kind whose parent is the root: the root's name,
        // exactly as upstream.
        let direct = item("/home/u/node_modules", Kind::Node);
        assert_eq!(item_title(&direct, &root()), "u");
        // Vague name directly under the root cannot walk anywhere.
        let vague_top = item("/home/u/cache", Kind::Caches);
        assert_eq!(item_title(&vague_top, &root()), "cache");
        // Non-project, non-vague name keeps its own name.
        let models = item("/home/u/models", Kind::Models);
        assert_eq!(item_title(&models, &root()), "models");
    }

    #[test]
    fn inspect_item_fields() {
        let it = item("/home/u/dev/app/node_modules", Kind::Node);
        let seen = inspect_item(&it, &root(), NOW);
        assert_eq!(seen.title, "dev/app");
        assert_eq!(seen.kind_label, "node_modules");
        assert_eq!(seen.path, PathBuf::from("/home/u/dev/app/node_modules"));
        assert_eq!(seen.bytes, 5_000_000);
        assert_eq!(seen.age_days, 40);
        assert_eq!(seen.remedy, "Comes back with npm install");
        assert!(seen.is_dir);
    }

    fn node(path: &str, category: Option<Kind>) -> Node {
        let path = PathBuf::from(path);
        Node {
            name: name_of(&path),
            path,
            bytes: 9_000_000,
            files: 3,
            denied: false,
            incomplete: false,
            protected: false,
            modified: NOW,
            newest: NOW - 2 * SECONDS_PER_DAY,
            category,
            contains_checkout: false,
            identity: Default::default(),
            marks: 0,
            is_project: false,
            cache_tag: false,
            linked: false,
            gitdir: None,
            inspect_only: false,
            managed_data: false,
            contains_managed: false,
            configured: false,
            children: Vec::new(),
            loose: Vec::new(),
        }
    }

    #[test]
    fn inspect_node_folder_and_bloat() {
        let folder = inspect_node(&node("/home/u/dev", None), &root(), NOW);
        assert_eq!(folder.title, "dev");
        assert_eq!(folder.kind_label, "Folder");
        assert_eq!(folder.remedy, "");
        assert_eq!(folder.age_days, 2);
        assert!(folder.is_dir);

        let bloat = inspect_node(&node("/home/u/proj/target", Some(Kind::Rust)), &root(), NOW);
        assert_eq!(bloat.title, "proj");
        assert_eq!(bloat.kind_label, "Rust builds");
        assert_eq!(bloat.remedy, "Comes back with cargo build");
    }

    #[test]
    fn inspect_file_fields() {
        let path = PathBuf::from("/home/u/big.iso");
        let seen = inspect_file("big.iso", &path, 4_000_000_000, NOW - SECONDS_PER_DAY, NOW);
        assert_eq!(seen.title, "big.iso");
        assert_eq!(seen.kind_label, "One large file");
        assert_eq!(seen.path, path);
        assert_eq!(seen.bytes, 4_000_000_000);
        assert_eq!(seen.age_days, 1);
        assert_eq!(seen.remedy, "");
        assert!(!seen.is_dir);
    }

    #[test]
    fn configured_title_is_its_own_name() {
        // A configured target may be shared, so no project title.
        let mut configured = item("/home/u/dev/app/shared-target", Kind::Rust);
        configured.configured = true;
        assert_eq!(item_title(&configured, &root()), "shared-target");
        let seen = inspect_item(&configured, &root(), NOW);
        assert_eq!(seen.title, "shared-target");
        assert_eq!(seen.status, "Configured Cargo target");

        let mut node = node("/home/u/dev/app/shared-target", Some(Kind::Rust));
        node.configured = true;
        let seen = inspect_node(&node, &root(), NOW);
        assert_eq!(seen.title, "shared-target");
        assert_eq!(seen.status, "Configured Cargo target");
    }

    #[test]
    fn unmatched_remedy_outside_the_current_filters() {
        let it = item("/home/u/dev/app/node_modules", Kind::Node);
        let seen = inspect_item_filtered(&it, &root(), NOW, false);
        assert_eq!(seen.remedy, "Outside the current filters");
        assert_eq!(seen.title, "dev/app");
        // Matched keeps the kind remedy.
        let seen = inspect_item_filtered(&it, &root(), NOW, true);
        assert_eq!(seen.remedy, "Comes back with npm install");

        let bloat = node("/home/u/proj/target", Some(Kind::Rust));
        let seen = inspect_node_filtered(&bloat, &root(), NOW, false);
        assert_eq!(seen.remedy, "Outside the current filters");
        // A plain folder has no filter standing to report.
        let folder = node("/home/u/dev", None);
        let seen = inspect_node_filtered(&folder, &root(), NOW, false);
        assert_eq!(seen.remedy, "");
    }

    #[test]
    fn root_title_is_the_root_name() {
        let mut root_node = node("/home/u", None);
        root_node.name = String::new();
        let seen = inspect_node(&root_node, &root(), NOW);
        assert_eq!(seen.title, "u");
        let root_item = item("/home/u", Kind::Caches);
        assert_eq!(item_title(&root_item, &root()), "u");
        assert_eq!(inspect_item(&root_item, &root(), NOW).title, "u");
    }
}
