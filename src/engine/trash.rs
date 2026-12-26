//! Trash eligibility and revalidation, ported from upstream
//! `bulk.blood` (`Disk.can_trash`, `protected_folder`, `personal_name`,
//! `App.move_selection`) and `main.blood` (`same_entry`, the worker's
//! "Item changed or protected" refusal).
//!
//! Adaptations from the upstream node-index model to this crate's
//! [`Item`] values:
//! - `can_trash` keeps every upstream condition that lives on the item
//!   (not the scan root, not inspect-only, a draining kind, no managed
//!   data inside, a complete scan, non-zero size). The upstream
//!   `matched` filter check stays with the caller, which owns the
//!   filters; `role != MANAGED_DATA` is represented by `inspect_only`,
//!   and `folder.dir` is re-checked against the live filesystem in
//!   [`revalidate`].
//! - `personal_name` takes [`Path`]s instead of strings and runs the
//!   upstream string rules on their lossy text. A non-UTF-8 name
//!   therefore contains U+FFFD and is refused, exactly as upstream
//!   refuses a display name carrying the replacement character. The
//!   home path is expected without a trailing slash, as `$HOME`
//!   normally is.
//!
//! Revalidation compares the final path without following a replacement
//! symlink. A pathname can still change between this check and the
//! external Trash command; upstream accepts the same race.

use std::fs;
use std::path::{Path, PathBuf};

use super::classify::Kind;
#[cfg(target_os = "linux")]
use super::classify::{Cleanup, linux_cleanup_start};
use super::scan::{EntryId, Item};

/// Upstream's refusal when an item no longer matches the scan.
const CHANGED: &str = "Item changed or protected. Rescan before cleanup.";

/// Upstream's refusal for a path that cannot be handed to the Trash
/// tool safely (relative, or carrying U+FFFD from a lossy name).
const UNSAFE_PATH: &str = "Cannot safely move this path to Trash";

/// Whether a folder name is protected from manual cleanup. Ported
/// exactly from upstream `protected_folder`; the caller lowercases the
/// name first, as upstream's `personal_name` and scan both do.
// Manual (personal-folder) selection is a later wave; the rules are
// ported and unit-tested now so eligibility cannot drift.
#[allow(dead_code)]
pub fn protected_folder(name: &str) -> bool {
    name == "library"
        || name == "system"
        || name == "applications"
        || name.ends_with(".app")
        || name.ends_with(".photoslibrary")
        || name.ends_with(".bundle")
        || name.ends_with(".framework")
}

/// Whether `path` names a personal folder under `home` that manual
/// cleanup may offer. Ported from upstream `personal_name`: the path
/// must sit strictly below a non-root absolute home, carry no U+FFFD
/// or newline, and its lowercased home-relative part must contain no
/// hidden (`.`) component, no `//`, and no protected component; the
/// standard home folders themselves are never personal cleanup
/// targets. Manual cleanup never makes a folder a suggested cleanup
/// candidate.
#[allow(dead_code)]
pub fn personal_name(path: &Path, home: &Path) -> bool {
    let home_text = home.to_string_lossy();
    let path_text = path.to_string_lossy();
    if home_text == "/"
        || !home_text.starts_with('/')
        || !path_text.starts_with(&format!("{home_text}/"))
    {
        return false;
    }
    if path_text.contains('\u{fffd}') || path_text.contains('\n') || path_text.contains('\r') {
        return false;
    }
    // The prefix check above makes home_text.len() a char boundary.
    let relative = path_text[home_text.len()..].to_ascii_lowercase();
    if relative.contains("/.") || relative.contains("//") {
        return false;
    }
    if relative.split('/').any(protected_folder) {
        return false;
    }
    !matches!(
        relative.as_str(),
        "/downloads"
            | "/desktop"
            | "/documents"
            | "/movies"
            | "/music"
            | "/pictures"
            | "/public"
            | "/sites"
    )
}

/// Whether the scan may offer to move `item` to the Trash. The caller
/// additionally checks that the item matches the current filters
/// (upstream `matched`).
pub fn can_trash(item: &Item, root: &Path) -> bool {
    item.path != root
        && !item.inspect_only
        && item.kind.drains()
        && !item.contains_managed
        && !item.incomplete
        && item.bytes > 0
}

/// Why `item` cannot move to the Trash, for display beside it, or
/// `None` when [`can_trash`] holds.
pub fn trash_block_reason(item: &Item, root: &Path) -> Option<&'static str> {
    if can_trash(item, root) {
        None
    } else if item.inspect_only {
        Some("Managed · review only")
    } else if item.kind == Kind::Tree {
        Some("Review only · no files will move")
    } else if item.kind == Kind::Trash {
        Some("Empty the Trash to free the space")
    } else if item.incomplete {
        Some("Incomplete scan")
    } else if item.contains_managed {
        Some("Contains managed data")
    } else if item.path == root {
        Some("Scan root · review only")
    } else {
        Some("Nothing to move")
    }
}

/// Re-check `item` against the live filesystem immediately before it
/// moves: still eligible, a safe absolute path that is neither the
/// scan root nor home, still a real directory (not a symlink, not a
/// file, not gone), still the exact entry the scan measured
/// (device/inode/mtime, upstream `same_entry`), and on Linux not
/// inside a managed or protected cleanup root.
pub fn revalidate(
    item: &Item,
    root: &Path,
    home: &Path,
    extra_roots: &[PathBuf],
) -> Result<(), String> {
    if !can_trash(item, root) {
        return Err(CHANGED.to_string());
    }
    let path = item.path.as_path();
    if !path.is_absolute() || path.to_string_lossy().contains('\u{fffd}') {
        return Err(UNSAFE_PATH.to_string());
    }
    if path == home || path == root {
        return Err(CHANGED.to_string());
    }
    let meta = fs::symlink_metadata(path).map_err(|_| CHANGED.to_string())?;
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return Err(CHANGED.to_string());
    }
    check_identity(&meta, item.identity)?;
    check_linux_cleanup(path, extra_roots)
}

/// Upstream `same_entry` for a directory: a recorded identity is
/// required (zero device or inode never matches), and device, inode
/// and modification time must all still agree.
fn check_identity(meta: &fs::Metadata, identity: EntryId) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let seconds = i64::try_from(identity.seconds).unwrap_or(-1);
        if identity.device == 0
            || identity.ino == 0
            || meta.dev() != identity.device
            || meta.ino() != identity.ino
            || meta.mtime() != seconds
            || meta.mtime_nsec() != i64::from(identity.nanos)
        {
            return Err(CHANGED.to_string());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, identity);
        Err("Trash is not supported on this platform".to_string())
    }
}

/// On Linux, a path at or below a managed or protected cleanup root
/// (upstream `linux_cleanup_start`, including the caller's configured
/// extra roots) never moves through generic cleanup.
fn check_linux_cleanup(path: &Path, extra_roots: &[PathBuf]) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        match linux_cleanup_start(path, extra_roots) {
            Cleanup::Normal => Ok(()),
            Cleanup::Managed => {
                Err("Managed data. Use the package manager for cleanup.".to_string())
            }
            Cleanup::Protected => Err("Protected data cannot move to Trash.".to_string()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, extra_roots);
        Ok(())
    }
}

/// Something that can move one validated path to the system Trash.
/// The real backend lives in `crate::platform`; tests use a fake so
/// they never trash a real path.
pub trait TrashBackend {
    fn trash(&self, path: &Path) -> Result<(), String>;
}

/// The outcome of one item in a [`move_selection`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub result: Result<(), String>,
}

/// Move a whole selection to the Trash. The entire selection is
/// revalidated before the first move (upstream `App.move_selection`):
/// if any item fails, nothing moves and every outcome carries that
/// failure. Otherwise each item moves in order and a per-item failure
/// is reported in its outcome without stopping the rest.
pub fn move_selection(
    items: &[&Item],
    root: &Path,
    home: &Path,
    extra_roots: &[PathBuf],
    backend: &dyn TrashBackend,
) -> Vec<MoveOutcome> {
    for item in items {
        if let Err(reason) = revalidate(item, root, home, extra_roots) {
            let problem = format!("Selection changed. Review the paths again. {reason}");
            return items
                .iter()
                .map(|item| MoveOutcome {
                    path: item.path.clone(),
                    bytes: item.bytes,
                    result: Err(problem.clone()),
                })
                .collect();
        }
    }
    items
        .iter()
        .map(|item| MoveOutcome {
            path: item.path.clone(),
            bytes: item.bytes,
            result: backend.trash(&item.path),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records every path it is asked to trash and fails the listed
    /// ones. Tests must never trash real paths, so this is the only
    /// backend they use.
    struct FakeBackend {
        calls: RefCell<Vec<PathBuf>>,
        fail: Vec<PathBuf>,
    }

    impl FakeBackend {
        fn new(fail: Vec<PathBuf>) -> Self {
            FakeBackend {
                calls: RefCell::new(Vec::new()),
                fail,
            }
        }
    }

    impl TrashBackend for FakeBackend {
        fn trash(&self, path: &Path) -> Result<(), String> {
            self.calls.borrow_mut().push(path.to_path_buf());
            if self.fail.iter().any(|failed| failed == path) {
                Err("fake failure".to_string())
            } else {
                Ok(())
            }
        }
    }

    fn item(path: PathBuf) -> Item {
        Item {
            path,
            name: "node_modules".to_string(),
            kind: Kind::Node,
            bytes: 4096,
            newest: 0,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: EntryId::default(),
        }
    }

    fn fixture(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("leech-rs-trash-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn identity_of(path: &Path) -> EntryId {
        use std::os::unix::fs::MetadataExt;

        let meta = fs::symlink_metadata(path).unwrap();
        EntryId {
            device: meta.dev(),
            ino: meta.ino(),
            seconds: u64::try_from(meta.mtime()).unwrap_or(0),
            nanos: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
        }
    }

    /// A real directory under a fresh fixture root, with the identity
    /// the scan would have recorded for it. Returns (root, item).
    #[cfg(unix)]
    fn real_item(tag: &str) -> (PathBuf, Item) {
        let root = fixture(tag);
        let target = root.join("app/node_modules");
        fs::create_dir_all(&target).unwrap();
        let mut item = item(target);
        item.identity = identity_of(&item.path);
        (root, item)
    }

    #[test]
    fn protected_folder_matches_upstream_names() {
        for name in [
            "library",
            "system",
            "applications",
            "foo.app",
            "photos.photoslibrary",
            "thing.bundle",
            "kit.framework",
        ] {
            assert!(protected_folder(name), "{name}");
        }
        for name in ["downloads", "library2", "app", "node_modules", ""] {
            assert!(!protected_folder(name), "{name}");
        }
    }

    #[test]
    fn personal_name_standard_and_protected_folders() {
        let home = Path::new("/home/tester");
        // The standard home folders themselves are never targets.
        for name in [
            "Downloads",
            "Desktop",
            "Documents",
            "Movies",
            "Music",
            "Pictures",
            "Public",
            "Sites",
        ] {
            assert!(!personal_name(&home.join(name), home), "{name}");
        }
        // A protected component anywhere below home refuses the path.
        assert!(!personal_name(
            Path::new("/home/tester/Library/Caches/app"),
            home
        ));
        assert!(!personal_name(
            Path::new("/home/tester/proj/Library/cache"),
            home
        ));
        assert!(!personal_name(
            Path::new("/home/tester/Apps/Foo.app/Contents"),
            home
        ));
        // Ordinary project folders are personal, including below a
        // standard folder (only the folder itself is protected).
        assert!(personal_name(
            Path::new("/home/tester/proj/node_modules"),
            home
        ));
        assert!(personal_name(
            Path::new("/home/tester/Downloads/old-build"),
            home
        ));
    }

    #[test]
    fn personal_name_hidden_outside_and_malformed() {
        let home = Path::new("/home/tester");
        // Hidden components refuse the path.
        assert!(!personal_name(Path::new("/home/tester/.cache/app"), home));
        assert!(!personal_name(Path::new("/home/tester/proj/.hidden"), home));
        // Outside home, home itself, and a sibling sharing the prefix.
        assert!(!personal_name(Path::new("/home/other/proj"), home));
        assert!(!personal_name(home, home));
        assert!(!personal_name(Path::new("/home/tester2/proj"), home));
        assert!(!personal_name(
            Path::new("/home/tester/proj"),
            Path::new("/")
        ));
        // Malformed names: doubled slash, replacement character,
        // newline.
        assert!(!personal_name(Path::new("/home/tester//proj"), home));
        assert!(!personal_name(Path::new("/home/tester/pr\u{fffd}j"), home));
        assert!(!personal_name(Path::new("/home/tester/pr\nj"), home));
    }

    #[test]
    fn can_trash_matrix() {
        let root = Path::new("/scan");
        let base = || item(PathBuf::from("/scan/app/node_modules"));
        assert!(can_trash(&base(), root));

        let mut it = base();
        it.inspect_only = true;
        assert!(!can_trash(&it, root), "inspect_only");

        let mut it = base();
        it.kind = Kind::Tree;
        assert!(!can_trash(&it, root), "Tree does not drain");

        let mut it = base();
        it.kind = Kind::Trash;
        assert!(!can_trash(&it, root), "Trash does not drain");

        let mut it = base();
        it.incomplete = true;
        assert!(!can_trash(&it, root), "incomplete");

        let mut it = base();
        it.contains_managed = true;
        assert!(!can_trash(&it, root), "contains_managed");

        let mut it = base();
        it.bytes = 0;
        assert!(!can_trash(&it, root), "zero bytes");

        let it = item(PathBuf::from("/scan"));
        assert!(!can_trash(&it, root), "the scan root itself");
    }

    #[test]
    fn trash_block_reason_names_the_blocker() {
        let root = Path::new("/scan");
        let base = || item(PathBuf::from("/scan/app/node_modules"));
        assert_eq!(trash_block_reason(&base(), root), None);

        let mut it = base();
        it.inspect_only = true;
        assert_eq!(trash_block_reason(&it, root), Some("Managed · review only"));

        let mut it = base();
        it.kind = Kind::Tree;
        assert_eq!(
            trash_block_reason(&it, root),
            Some("Review only · no files will move")
        );

        let mut it = base();
        it.kind = Kind::Trash;
        assert_eq!(
            trash_block_reason(&it, root),
            Some("Empty the Trash to free the space")
        );

        let mut it = base();
        it.incomplete = true;
        assert_eq!(trash_block_reason(&it, root), Some("Incomplete scan"));

        let mut it = base();
        it.contains_managed = true;
        assert_eq!(trash_block_reason(&it, root), Some("Contains managed data"));

        let mut it = base();
        it.bytes = 0;
        assert_eq!(trash_block_reason(&it, root), Some("Nothing to move"));

        let it = item(PathBuf::from("/scan"));
        assert_eq!(
            trash_block_reason(&it, root),
            Some("Scan root · review only")
        );
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_accepts_unchanged_directory() {
        let (root, item) = real_item("ok");
        let home = root.join("home");
        assert_eq!(revalidate(&item, &root, &home, &[]), Ok(()));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_rejects_gone_directory() {
        let (root, item) = real_item("gone");
        fs::remove_dir_all(&item.path).unwrap();
        let home = root.join("home");
        assert!(revalidate(&item, &root, &home, &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_rejects_symlink_replacement() {
        let (root, item) = real_item("symlink");
        fs::remove_dir_all(&item.path).unwrap();
        std::os::unix::fs::symlink(&root, &item.path).unwrap();
        let home = root.join("home");
        assert!(revalidate(&item, &root, &home, &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_rejects_identity_mismatch() {
        let (root, mut item) = real_item("identity");
        item.identity.ino += 1;
        let home = root.join("home");
        assert!(revalidate(&item, &root, &home, &[]).is_err());
        // A zero identity never matches either (upstream same_entry).
        item.identity = EntryId::default();
        assert!(revalidate(&item, &root, &home, &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_rejects_file_instead_of_directory() {
        let root = fixture("file");
        let target = root.join("app/node_modules");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"not a directory").unwrap();
        let mut item = item(target);
        item.identity = identity_of(&item.path);
        let home = root.join("home");
        assert!(revalidate(&item, &root, &home, &[]).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn move_selection_validates_all_before_moving_any() {
        let (root, good) = real_item("bulk-good");
        let other = root.join("other/node_modules");
        fs::create_dir_all(&other).unwrap();
        let mut bad = item(other);
        bad.identity = identity_of(&bad.path);
        bad.identity.ino += 1;

        let backend = FakeBackend::new(Vec::new());
        let home = root.join("home");
        let outcomes = move_selection(&[&good, &bad], &root, &home, &[], &backend);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_err()));
        assert!(
            backend.calls.borrow().is_empty(),
            "nothing may move when one item fails validation"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn move_selection_continues_after_per_item_failure() {
        let (root, first) = real_item("bulk-first");
        let other = root.join("other/node_modules");
        fs::create_dir_all(&other).unwrap();
        let mut second = item(other);
        second.identity = identity_of(&second.path);

        let backend = FakeBackend::new(vec![first.path.clone()]);
        let home = root.join("home");
        let outcomes = move_selection(&[&first, &second], &root, &home, &[], &backend);
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].path, first.path);
        assert_eq!(outcomes[0].bytes, first.bytes);
        assert_eq!(outcomes[0].result, Err("fake failure".to_string()));
        assert_eq!(outcomes[1].path, second.path);
        assert_eq!(outcomes[1].result, Ok(()));
        assert_eq!(
            *backend.calls.borrow(),
            vec![first.path.clone(), second.path.clone()]
        );
        let _ = fs::remove_dir_all(&root);
    }
}
