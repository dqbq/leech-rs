//! Trash eligibility and revalidation, ported from upstream
//! `bulk.blood` (`Disk.can_trash`, `protected_folder`, `personal_name`,
//! `App.can_select_item`, `App.toggle_item`, `App.move_selection`) and
//! `main.blood` (`same_entry`, `personal_path`, the worker's
//! "Item changed or protected" refusal), plus `same_folder`
//! (`scan.blood`) for manually selected folders.
//!
//! Two selection paths share the revalidation and move machinery:
//! suggested cleanup items ([`can_trash`] / [`revalidate`] /
//! [`move_selection`]) and manual Ctrl/Cmd-click selection of personal
//! folders and large files ([`manual_trash_eligibility`] /
//! [`revalidate_manual`] / [`move_manual_selection`]). Manual selection
//! never makes a folder a suggested cleanup candidate.
//!
//! Adaptations from the upstream node-index model to this crate's
//! [`Item`] values:
//! - `can_trash` keeps every upstream condition that lives on the item
//!   (not the scan root, not inspect-only, a draining kind, no managed
//!   data inside, a complete scan, non-zero size). The upstream
//!   `matched` filter check stays with the caller, which owns the
//!   filters, but [`move_selection_rechecked`] takes it as a closure
//!   and re-runs it in both validation passes; `role != MANAGED_DATA`
//!   is represented by `inspect_only`, and `folder.dir` is re-checked
//!   against the live filesystem in [`revalidate`].
//! - `personal_name` takes [`Path`]s instead of strings and runs the
//!   upstream string rules on their lossy text. A non-UTF-8 name
//!   therefore contains U+FFFD and is refused, exactly as upstream
//!   refuses a display name carrying the replacement character. The
//!   home path is expected without a trailing slash, as `$HOME`
//!   normally is.
//!
//! Revalidation compares the final path without following a replacement
//! symlink. A pathname can still change between this check and the
//! external Trash command; upstream accepts the same race. The move
//! loop narrows that window by revalidating each item immediately
//! before its own backend call, after the all-items-first gate. The
//! engine imposes no timeout on the backend: the platform Trash tool
//! (for example `/usr/bin/trash` on macOS) may block, and a hung tool
//! blocks the remaining items rather than moving them unvalidated.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use super::classify::{Cleanup, linux_cleanup_start};
use super::classify::{Kind, MARK_GIT};
#[cfg(unix)]
use super::classify::{MARK_BARE, MARK_CACHE_TAG, classify, holds_projects, mark_of};
use super::scan::{EntryId, FileNode, Item, Node};

/// Upstream's refusal when an item no longer matches the scan.
const CHANGED: &str = "Item changed or protected. Rescan before cleanup.";

/// Upstream's whole-selection refusal when revalidation fails. The
/// move outcomes append the failing path after this exact sentence.
const SELECTION_CHANGED: &str = "Selection changed. Review the paths again.";

/// Upstream's refusal for a path that cannot be handed to the Trash
/// tool safely (relative, or carrying U+FFFD from a lossy name).
const UNSAFE_PATH: &str = "Cannot safely move this path to Trash";

/// Upstream's Windows answer to every Trash job: Leech never moves
/// files there, the user reviews the folder in Explorer. Surfaced
/// once — by [`can_trash`]/[`trash_block_reason`] in the UI and by
/// the move path as a whole — never as a per-item backend failure.
#[cfg_attr(not(windows), allow(dead_code))]
pub const WINDOWS_REVIEW: &str = "Use File Explorer to review this folder.";

/// Whether a folder name is protected from manual cleanup. Ported
/// exactly from upstream `protected_folder`; the caller lowercases the
/// name first, as upstream's `personal_name` and scan both do.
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
/// candidate. Only the Unix manual-selection path calls this (its
/// rules are Unix path rules), hence the allowance elsewhere.
#[cfg_attr(not(unix), allow(dead_code))]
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
/// (upstream `matched`). On Windows nothing may move — upstream
/// answers every Trash job with [`WINDOWS_REVIEW`] — so this is
/// always false there and the block reason carries the instruction.
pub fn can_trash(item: &Item, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = (item, root);
        false
    }
    #[cfg(not(windows))]
    {
        item.path != root
            && !item.inspect_only
            && item.kind.drains()
            && !item.contains_managed
            && !item.incomplete
            && item.bytes > 0
    }
}

/// Why `item` cannot move to the Trash, for display beside it, or
/// `None` when [`can_trash`] holds.
#[allow(dead_code)]
pub fn trash_block_reason(item: &Item, root: &Path) -> Option<&'static str> {
    if can_trash(item, root) {
        None
    } else if cfg!(windows) {
        Some(WINDOWS_REVIEW)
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

/// A file at least this large gets its own tile and may be manually
/// selected (upstream `BIG_FILE` in `scan.blood`); smaller files are
/// only ever moved as part of a selected folder.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub const MANUAL_BIG_FILE_BYTES: u64 = 1_000_000;

/// Upstream's selection hint for a node manual cleanup refuses.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
const PROTECTED_HINT: &str = "Protected item or outside your home folder.";

/// What a manually selected node is: a whole folder (with the file
/// count the scan measured, for [`revalidate_manual`]'s rescan check,
/// upstream `TrashTarget.Folder { bytes, files }`) or one large file
/// (upstream `TrashTarget.File`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub enum ManualTarget {
    Folder { files: u64 },
    File,
}

/// One manually selected node that passed
/// [`manual_trash_eligibility`], carrying everything revalidation
/// needs: the exact path, the scanned byte total, and the entry
/// identity to compare against the live filesystem before moving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualItem {
    pub path: PathBuf,
    pub bytes: u64,
    pub identity: EntryId,
    pub target: ManualTarget,
}

/// A clicked node offered for manual selection: a folder tile
/// ([`Node`]) or a large-file tile ([`FileNode`]).
#[derive(Debug, Clone, Copy)]
pub enum ManualNode<'a> {
    Folder(&'a Node),
    File(&'a FileNode),
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
impl ManualNode<'_> {
    fn path(&self) -> &Path {
        match self {
            ManualNode::Folder(node) => &node.path,
            ManualNode::File(file) => &file.path,
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            ManualNode::Folder(node) => node.bytes,
            ManualNode::File(file) => file.bytes,
        }
    }
}

/// The path the personal-folder rules judge. On macOS a scan rooted at
/// `/` reports paths under `/System/Volumes/Data`; upstream
/// `can_select_item` strips that prefix before `personal_name`, and
/// the worker trashes the stripped (`usual_path`) form. Here the
/// stored path stays as scanned — identity checks and the Trash tool
/// see the real path — and only the personal rules see the stripped
/// form, which names the same files through the firmlink.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn personal_check_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(rest) = path.strip_prefix("/System/Volumes/Data")
            && !rest.as_os_str().is_empty()
        {
            return Path::new("/").join(rest);
        }
    }
    path.to_path_buf()
}

/// Whether `ancestors` is the exact chain from the scan root down to
/// the node's parent and every ancestor may contain a manual
/// selection. Upstream `can_select_item` walks parents to the root
/// requiring role PROJECT, no `GIT` mark, and non-zero bytes; here
/// `is_project` is that role. The chain itself is verified (first is
/// `root`, each is the next one's parent, the last is the node's
/// parent, `focus` is on the chain, the node sits strictly below
/// `focus`) so a stale or mismatched chain from the UI cannot smuggle
/// a node past the ancestor rules.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn ancestor_chain_ok(path: &Path, ancestors: &[&Node], root: &Path, focus: &Path) -> bool {
    let Some((first, _)) = ancestors.split_first() else {
        return false;
    };
    if first.path != root || path == root || path == focus || !path.starts_with(focus) {
        return false;
    }
    if !ancestors.iter().any(|ancestor| ancestor.path == focus) {
        return false;
    }
    if ancestors
        .windows(2)
        .any(|pair| pair[1].path.parent() != Some(pair[0].path.as_path()))
    {
        return false;
    }
    if path.parent() != ancestors.last().map(|ancestor| ancestor.path.as_path()) {
        return false;
    }
    ancestors
        .iter()
        .all(|ancestor| ancestor.is_project && ancestor.marks & MARK_GIT == 0 && ancestor.bytes > 0)
}

/// Whether a folder subtree contains nothing manual cleanup must
/// protect. Upstream marks a folder `protected` when it is not role
/// PROJECT, carries a `GIT` mark, or has a protected descendant
/// (protection propagates to parents in `Disk.finish`), and
/// `can_select_item` refuses protected or incomplete folders. The
/// scan tree here records the same facts per node — `is_project`,
/// `marks`, `contains_checkout`, `contains_managed`, `incomplete`,
/// `category` — so the whole subtree is checked directly: a checkout,
/// a linked worktree, a bloat folder, a managed tree, or an
/// incompletely scanned folder anywhere inside refuses the selection.
/// (Unsafe loose entries — symlinks, hard links, hidden files — are
/// not recorded per node; [`revalidate_manual`]'s rescan catches them
/// before anything moves, so such a folder can be selected but never
/// moved. Upstream refuses it at selection time.)
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn folder_tree_clean(node: &Node) -> bool {
    node.is_project
        && node.marks & MARK_GIT == 0
        && !node.contains_checkout
        && !node.contains_managed
        && !node.managed_data
        && !node.inspect_only
        && !node.incomplete
        && node.category.is_none()
        && node.children.iter().all(folder_tree_clean)
}

/// Capture a large file's identity at selection time, verifying it is
/// still the file the scan measured. The scan records the identity
/// (upstream `file_ids`, here [`FileNode::identity`]); the live entry
/// must still be that exact device/inode/mtime, a regular file with
/// exactly one link. A [`FileNode`] without a recorded identity (zero
/// device or inode) is refused outright: the scan withholds the
/// identity exactly for entries manual cleanup must never move (APFS
/// clones, dataless or mounted entries), so capturing the live
/// identity here would resurrect a protected file on size and mtime
/// alone.
#[cfg(unix)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn capture_file_identity(file: &FileNode) -> Result<EntryId, &'static str> {
    use std::os::unix::fs::MetadataExt;

    if file.identity.device == 0 || file.identity.ino == 0 {
        return Err(CHANGED);
    }
    let meta = fs::symlink_metadata(&file.path).map_err(|_| CHANGED)?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(CHANGED);
    }
    if meta.dev() == 0
        || meta.ino() == 0
        || meta.blocks().saturating_mul(512) != file.bytes
        || i64::try_from(file.modified).unwrap_or(-1) != meta.mtime()
    {
        return Err(CHANGED);
    }
    let live = EntryId {
        device: meta.dev(),
        ino: meta.ino(),
        seconds: u64::try_from(meta.mtime()).unwrap_or(0),
        nanos: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
    };
    // The recorded scan identity must match exactly; a swap between
    // scan and click that preserves size and mtime second but not
    // inode or nanoseconds is refused here, not at move time. The
    // shared identity check also refuses a dataless entry on macOS.
    if file.identity != live || check_identity(&file.path, &meta, file.identity).is_err() {
        return Err(CHANGED);
    }
    Ok(live)
}

#[cfg(not(unix))]
#[allow(dead_code)]
fn capture_file_identity(_file: &FileNode) -> Result<EntryId, &'static str> {
    Err("Manual cleanup is not supported on this platform")
}

/// Whether a Ctrl/Cmd-clicked node may join a manual selection, and
/// the [`ManualItem`] to carry if so. Ported from upstream
/// `App.can_select_item` (`bulk.blood`), adapted to this crate's tree:
///
/// - `ancestors` is the chain from the scan `root` down to the node's
///   parent, root first; `focus` is the folder the map is showing.
///   The node must sit strictly below `focus`, neither root nor focus
///   itself is selectable, and every ancestor must be a project folder
///   with no checkout mark and non-zero bytes — so nothing inside a
///   checkout, a bloat folder, or a system/managed tree is selectable.
/// - The path must satisfy [`personal_name`] under `home`: strictly
///   below home, no hidden or protected component. The standard home
///   folders themselves (Documents, Downloads, …) are never
///   selectable; their contents are.
/// - A folder must additionally be completely scanned, non-empty,
///   carry a recorded identity, and contain no checkout, worktree,
///   bloat, or managed descendant (`folder_tree_clean`).
/// - A file must be at least [`MANUAL_BIG_FILE_BYTES`] and still match
///   the scan on disk (`capture_file_identity`).
///
/// Deviations from upstream, all deliberate: manual selection is
/// enabled on macOS and Linux only (upstream is macOS-only; the Linux
/// Trash backend exists here, and eligibility as well as
/// [`revalidate_manual`] run the Linux managed-root check upstream
/// never needed), and the UI-state gates upstream folds in (busy,
/// scanning, tree/matches-only filters) stay with the caller, as does
/// the union with suggested cleanup — a node [`can_trash`] accepts
/// may join a manual selection through that path instead. The refusal
/// text is upstream's selection hint, except an incomplete folder, a
/// changed file, and a Linux managed/protected root, which say so.
/// This entry point checks the built-in Linux roots; callers with
/// configured extra roots use [`manual_trash_eligibility_with_roots`]
/// so those roots refuse at selection time too, not only at move time.
pub fn manual_trash_eligibility(
    node: ManualNode<'_>,
    ancestors: &[&Node],
    root: &Path,
    focus: &Path,
    home: &Path,
) -> Result<ManualItem, &'static str> {
    manual_trash_eligibility_with_roots(node, ancestors, root, focus, home, &[])
}

/// [`manual_trash_eligibility`] with the caller's configured Linux
/// cleanup roots included in the managed/protected check.
pub fn manual_trash_eligibility_with_roots(
    node: ManualNode<'_>,
    ancestors: &[&Node],
    root: &Path,
    focus: &Path,
    home: &Path,
    extra_roots: &[PathBuf],
) -> Result<ManualItem, &'static str> {
    #[cfg(windows)]
    {
        let _ = (node, ancestors, root, focus, home, extra_roots);
        Err(WINDOWS_REVIEW)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (node, ancestors, root, focus, home, extra_roots);
        Err("Manual cleanup is not supported on this platform")
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let path = node.path();
        if node.bytes() == 0 || !ancestor_chain_ok(path, ancestors, root, focus) {
            return Err(PROTECTED_HINT);
        }
        if !personal_name(&personal_check_path(path), home) {
            return Err(PROTECTED_HINT);
        }
        // Linux managed/protected roots refuse at selection time, as
        // they do again in revalidation before anything moves.
        #[cfg(target_os = "linux")]
        match linux_cleanup_start(path, extra_roots) {
            Cleanup::Normal => {}
            Cleanup::Managed => {
                return Err("Managed data. Use the package manager for cleanup.");
            }
            Cleanup::Protected => return Err("Protected data cannot move to Trash."),
        }
        #[cfg(not(target_os = "linux"))]
        let _ = extra_roots;
        match node {
            ManualNode::Folder(folder) => {
                if folder.incomplete {
                    return Err("Leech could not check all contents.");
                }
                if !folder_tree_clean(folder)
                    || folder.identity.device == 0
                    || folder.identity.ino == 0
                {
                    return Err(PROTECTED_HINT);
                }
                Ok(ManualItem {
                    path: folder.path.clone(),
                    bytes: folder.bytes,
                    identity: folder.identity,
                    target: ManualTarget::Folder {
                        files: folder.files,
                    },
                })
            }
            ManualNode::File(file) => {
                if file.bytes < MANUAL_BIG_FILE_BYTES {
                    return Err(PROTECTED_HINT);
                }
                Ok(ManualItem {
                    path: file.path.clone(),
                    bytes: file.bytes,
                    identity: capture_file_identity(file)?,
                    target: ManualTarget::File,
                })
            }
        }
    }
}

/// Whether adding `candidate` to a manual selection would overlap an
/// already selected item — the candidate is, contains, or sits inside
/// a selected path. Upstream `App.toggle_item` refuses the overlap
/// with "Select the folder or its contents."; toggling an already
/// selected node off is the caller's job and should happen before
/// this check, since an equal path counts as a conflict here.
pub fn manual_selection_conflicts(selected: &[ManualItem], candidate: &Path) -> bool {
    selected.iter().any(|item| {
        item.path == candidate
            || candidate.starts_with(&item.path)
            || item.path.starts_with(candidate)
    })
}

/// Re-check `item` against the live filesystem immediately before it
/// moves: still eligible, a safe absolute path (the macOS Trash tool
/// takes the path as a bare argument, so a relative path must never
/// reach it; the same check guards the manual path) that is neither the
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
    // Windows moves nothing; say so once, upstream's way, instead of
    // reporting the item as changed.
    if cfg!(windows) {
        return Err(WINDOWS_REVIEW.to_string());
    }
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
    check_identity(path, &meta, item.identity)?;
    check_linux_cleanup(path, extra_roots)
}

/// Re-check a manually selected item against the live filesystem
/// immediately before it moves, mirroring the upstream worker
/// (`main.blood`): the path must still be a personal path
/// (`personal_path`: [`personal_name`] plus real, checkout-free
/// ancestors up to a real home), a file must still be the exact
/// regular, single-link entry captured at selection, and a folder
/// must still be the exact entry with a subtree that rescans to the
/// same bytes and file count with nothing protected inside
/// (`same_folder`), with the personal check repeated after the
/// rescan. On Linux a managed or protected cleanup root also refuses,
/// as in [`revalidate`]. Any failure is upstream's
/// "Item changed or protected. Rescan before cleanup." (or the
/// managed/protected wording on Linux); nothing moves on a guess.
pub fn revalidate_manual(
    item: &ManualItem,
    home: &Path,
    extra_roots: &[PathBuf],
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = (item, home, extra_roots);
        Err(WINDOWS_REVIEW.to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (item, home, extra_roots);
        Err("Trash is not supported on this platform".to_string())
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let path = item.path.as_path();
        if !path.is_absolute() || path.to_string_lossy().contains('\u{fffd}') {
            return Err(UNSAFE_PATH.to_string());
        }
        if path == home {
            return Err(CHANGED.to_string());
        }
        let judged = personal_check_path(path);
        if !personal_path(&judged, home) {
            return Err(CHANGED.to_string());
        }
        check_linux_cleanup(path, extra_roots)?;
        let meta = fs::symlink_metadata(path).map_err(|_| CHANGED.to_string())?;
        match item.target {
            ManualTarget::File => {
                use std::os::unix::fs::MetadataExt;

                if !meta.file_type().is_file() || meta.nlink() != 1 {
                    return Err(CHANGED.to_string());
                }
                check_identity(path, &meta, item.identity)
            }
            ManualTarget::Folder { files } => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(CHANGED.to_string());
                }
                check_identity(path, &meta, item.identity)?;
                if !same_folder(path, item.bytes, files) {
                    return Err(CHANGED.to_string());
                }
                // The rescan took time; the folder and its ancestors
                // must still be exactly what was checked.
                let meta = fs::symlink_metadata(path).map_err(|_| CHANGED.to_string())?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(CHANGED.to_string());
                }
                check_identity(path, &meta, item.identity)?;
                if !personal_path(&judged, home) {
                    return Err(CHANGED.to_string());
                }
                Ok(())
            }
        }
    }
}

/// Whether `path` is a personal path on the live filesystem, not just
/// by name. Ported from upstream `personal_path`: [`personal_name`]
/// holds, `home` is a real directory (not a symlink), every ancestor
/// between home and the target is a real directory containing no
/// `.git`, and home itself contains no `.git` — a scan can start
/// inside a checkout or through a symlink, so the parents outside the
/// scan are checked too. (`.GIT` is checked alongside `.git`: the
/// scan's marker match is case-insensitive, and on a case-sensitive
/// filesystem upstream's single lstat would miss it. A dataless
/// iCloud placeholder target, which upstream also refuses on macOS,
/// is refused by `check_identity`'s `SF_DATALESS` check; dataless
/// ancestors are not separately detected.)
#[cfg(unix)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn personal_path(path: &Path, home: &Path) -> bool {
    fn real_dir(path: &Path) -> bool {
        fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false)
    }
    fn no_checkout(dir: &Path) -> bool {
        [".git", ".GIT"].iter().all(|name| {
            matches!(
                fs::symlink_metadata(dir.join(name)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
        })
    }

    if !personal_name(path, home) || !real_dir(home) {
        return false;
    }
    let mut dir = path.parent();
    while let Some(ancestor) = dir {
        if ancestor == home {
            break;
        }
        if !ancestor.starts_with(home) || !real_dir(ancestor) || !no_checkout(ancestor) {
            return false;
        }
        dir = ancestor.parent();
    }
    dir == Some(home) && no_checkout(home)
}

/// Whether the folder at `path` still rescans to exactly `bytes`
/// allocated bytes in `files` non-directory entries with nothing
/// protected inside. Ported from upstream `same_folder`, which
/// rescans with the real scanner and requires the root unprotected,
/// complete, and byte/file-exact: a parent mtime alone cannot detect
/// a new checkout or unreadable child deeper down. This walk
/// reproduces the observable outcome without the scanner:
///
/// - every descendant folder must still hold projects
///   ([`holds_projects`]), not classify as bloat ([`classify`] with
///   the same parent/grandparent/beside-marker context the scan
///   used), not be a bare repository, and not carry a protected name;
/// - every entry must be a directory or a regular single-link file —
///   symlinks, hard links, and special files are the unsafe entries
///   upstream marks protected, as is any hidden entry other than a
///   `.DS_Store` file (which also refuses any `.git`, anywhere);
/// - an unreadable folder is an incomplete rescan and refuses;
/// - totals use allocated blocks with no hard-link deduplication
///   (hard links already refused), matching the scan's accounting
///   for a subtree with no shared files; a file whose other link was
///   counted elsewhere in the scan therefore refuses here, which is
///   the safe direction.
///
/// One marker is not reproduced: `CACHEDIR.TAG` only counts in the
/// scan with its signature verified, so the walk ignores that mark —
/// a folder that became bloat solely through a new valid tag changes
/// the file count and is caught by the totals.
#[cfg(unix)]
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
fn same_folder(path: &Path, bytes: u64, files: u64) -> bool {
    use std::os::unix::fs::MetadataExt;

    fn name_of(path: &Path) -> String {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    // One folder to judge: its path and name, the parent and
    // grandparent names and the parent's marker bits `classify`
    // needs, and whether it is the selected folder itself, whose own
    // name is never judged (upstream forces the rescan root to role
    // PROJECT).
    struct FolderWalk {
        dir: PathBuf,
        name: String,
        parent_name: String,
        grand_name: String,
        beside_marks: u16,
        is_root: bool,
    }

    let parent = path.parent().unwrap_or(path);
    let mut stack = vec![FolderWalk {
        dir: path.to_path_buf(),
        name: name_of(path),
        parent_name: name_of(parent),
        grand_name: parent.parent().map(name_of).unwrap_or_default(),
        beside_marks: 0,
        is_root: true,
    }];
    let mut total_bytes: u64 = 0;
    let mut total_files: u64 = 0;
    while let Some(walk) = stack.pop() {
        let FolderWalk {
            dir,
            name,
            parent_name,
            grand_name,
            beside_marks,
            is_root,
        } = walk;
        let Ok(read) = fs::read_dir(&dir) else {
            return false;
        };
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in read {
            let Ok(entry) = entry else {
                return false;
            };
            entries.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        }
        // This folder's own marker bits, as the scan computes them
        // (minus the signature-checked cache tag, see above).
        let mut own_marks: u16 = 0;
        for (entry_name, entry_path) in &entries {
            let regular = fs::symlink_metadata(entry_path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false);
            own_marks |= mark_of(entry_name, regular);
        }
        own_marks &= !MARK_CACHE_TAG;
        if !is_root
            && (own_marks & MARK_BARE == MARK_BARE
                || classify(
                    &name,
                    &parent_name,
                    &grand_name,
                    own_marks,
                    beside_marks,
                    true,
                )
                .is_some()
                || !holds_projects(&name, own_marks, true))
        {
            return false;
        }
        for (entry_name, entry_path) in entries {
            if entry_name.starts_with('.') && entry_name != ".DS_Store" {
                return false;
            }
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                return false;
            };
            let file_type = meta.file_type();
            if file_type.is_dir() {
                if protected_folder(&entry_name.to_ascii_lowercase()) {
                    return false;
                }
                stack.push(FolderWalk {
                    dir: entry_path,
                    name: entry_name,
                    parent_name: name.clone(),
                    grand_name: parent_name.clone(),
                    beside_marks: own_marks,
                    is_root: false,
                });
            } else if file_type.is_file() {
                if meta.nlink() != 1 || meta.dev() == 0 || meta.ino() == 0 {
                    return false;
                }
                total_files += 1;
                total_bytes = match total_bytes.checked_add(meta.blocks().saturating_mul(512)) {
                    Some(total) => total,
                    None => return false,
                };
                if total_files > files || total_bytes > bytes {
                    return false;
                }
            } else {
                return false;
            }
        }
    }
    total_bytes == bytes && total_files == files
}

/// `SF_DATALESS` on macOS: the contents live in the cloud, so moving
/// or even listing the entry would download it. Upstream refuses
/// dataless entries in `same_entry`; the scan withholds their
/// identity too, and this is the move-time backstop for an entry that
/// became dataless after the scan.
#[cfg(target_os = "macos")]
const SF_DATALESS: u32 = 0x4000_0000;

/// Whether the entry at `path` is dataless on macOS, read with
/// `lstat` (std metadata does not expose `st_flags`) and bound to the
/// recorded identity so a swapped entry cannot borrow the answer. Any
/// failure to read the flags counts as dataless: refuse, never guess.
#[cfg(target_os = "macos")]
fn dataless(path: &Path, identity: EntryId) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string for the call,
    // and `stat` is fully written by `lstat` on success before use.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return true;
    }
    u64::try_from(stat.st_dev).unwrap_or(0) != identity.device
        || stat.st_ino != identity.ino
        || stat.st_flags & SF_DATALESS != 0
}

/// Upstream `same_entry`: a recorded identity is required (zero
/// device or inode never matches), device, inode and modification
/// time must all still agree, and on macOS the entry must not be
/// dataless (`SF_DATALESS`).
fn check_identity(path: &Path, meta: &fs::Metadata, identity: EntryId) -> Result<(), String> {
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
        #[cfg(target_os = "macos")]
        if dataless(path, identity) {
            return Err(CHANGED.to_string());
        }
        #[cfg(not(target_os = "macos"))]
        let _ = path;
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = (path, meta, identity);
        Err(WINDOWS_REVIEW.to_string())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta, identity);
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
/// they never trash a real path. A backend call may block while the
/// platform tool runs — the engine sets no timeout (on macOS
/// `/usr/bin/trash` is waited on as-is) — so callers run moves off
/// the UI thread, and a hung tool stalls the remaining items instead
/// of letting them move on stale validation.
pub trait TrashBackend {
    fn trash(&self, path: &Path) -> Result<(), String>;
}

/// The outcome of one item in a [`move_selection`] call. On a
/// validation failure `result` is
/// `"Selection changed. Review the paths again."` followed by the
/// failing path, so the outcome names what changed even when the
/// failure is reported on every item of the selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub result: Result<(), String>,
}

/// Whether two selected paths overlap — equal, or one inside the
/// other. A nested draining selection (a cache and a folder inside
/// it) must never move as two items: the outer move takes the inner
/// with it, so the inner item's bytes would be counted twice and its
/// own move would chase a path that is already gone. The predicate
/// is containment alone; a zero-byte item is already refused by
/// [`can_trash`], so no byte test belongs here.
fn selection_overlaps(paths: &[&Path]) -> bool {
    paths.iter().enumerate().any(|(index, path)| {
        paths[index + 1..]
            .iter()
            .any(|other| path.starts_with(other) || other.starts_with(path))
    })
}

/// Move a whole selection to the Trash. The entire selection is
/// revalidated before the first move (upstream `App.move_selection`):
/// if any item fails, nothing moves and every outcome carries that
/// failure. Each item is then revalidated again immediately before
/// its own backend call, so a change made while earlier items moved
/// (by the user, another app, or the Trash tool itself) skips that
/// item with a failure outcome instead of moving it on the strength
/// of the first pass; the remaining items still move, each on its
/// own fresh check. A per-item Trash failure is likewise reported in
/// its outcome without stopping the rest. An overlapping selection
/// (a folder and something inside it) is refused outright.
pub fn move_selection(
    items: &[&Item],
    root: &Path,
    home: &Path,
    extra_roots: &[PathBuf],
    backend: &dyn TrashBackend,
) -> Vec<MoveOutcome> {
    move_selection_rechecked(items, root, home, extra_roots, backend, &|_| true)
}

/// [`move_selection`] with the caller's matched/scope predicate
/// re-run in both validation passes: `matched` answers whether the
/// item still passes the current filters and lies in the current
/// scope (upstream `matched`, which [`can_trash`] cannot see because
/// the caller owns the filters). An item that no longer matches
/// fails validation exactly like a changed item, in the all-first
/// gate and again immediately before its own move.
pub fn move_selection_rechecked(
    items: &[&Item],
    root: &Path,
    home: &Path,
    extra_roots: &[PathBuf],
    backend: &dyn TrashBackend,
    matched: &dyn Fn(&Item) -> bool,
) -> Vec<MoveOutcome> {
    let paths: Vec<&Path> = items.iter().map(|item| item.path.as_path()).collect();
    let overlaps = selection_overlaps(&paths);
    let entries: Vec<(PathBuf, u64)> = items
        .iter()
        .map(|item| (item.path.clone(), item.bytes))
        .collect();
    move_validated(entries, backend, &|index| {
        // On Windows the review instruction is the whole answer,
        // ahead of overlap and matched checks.
        if overlaps && !cfg!(windows) {
            Err("Select the folder or its contents.".to_string())
        } else if !cfg!(windows) && !matched(items[index]) {
            Err(CHANGED.to_string())
        } else {
            revalidate(items[index], root, home, extra_roots)
        }
    })
}

/// Move a whole manual selection to the Trash, with the same
/// all-or-nothing revalidation as [`move_selection`]: every item is
/// rechecked with [`revalidate_manual`] before the first move and
/// again immediately before its own move, an overlapping selection
/// (a folder and its contents, which [`manual_selection_conflicts`]
/// exists to prevent at click time) is refused outright, and
/// per-item failures are reported without stopping the rest.
pub fn move_manual_selection(
    items: &[ManualItem],
    home: &Path,
    extra_roots: &[PathBuf],
    backend: &dyn TrashBackend,
) -> Vec<MoveOutcome> {
    let paths: Vec<&Path> = items.iter().map(|item| item.path.as_path()).collect();
    let overlaps = selection_overlaps(&paths);
    let entries: Vec<(PathBuf, u64)> = items
        .iter()
        .map(|item| (item.path.clone(), item.bytes))
        .collect();
    move_validated(entries, backend, &|index| {
        if overlaps && !cfg!(windows) {
            Err("Select the folder or its contents.".to_string())
        } else {
            revalidate_manual(&items[index], home, extra_roots)
        }
    })
}

/// The outcome text for a validation failure at `path`: upstream's
/// exact sentence, then the failing path. The Windows review
/// instruction and the overlap refusal are whole answers of their
/// own and pass through unchanged.
fn validation_problem(reason: &str, path: &Path) -> String {
    if (cfg!(windows) && reason == WINDOWS_REVIEW)
        || reason == "Select the folder or its contents."
    {
        reason.to_string()
    } else {
        format!("{SELECTION_CHANGED} {}", path.display())
    }
}

/// Shared move loop. `validate` re-checks one entry by index. First
/// every entry is validated: if any fails, nothing moves and every
/// outcome carries that failure, naming the failing path (upstream
/// `App.move_selection`). Then each entry is validated again
/// immediately before its backend call; an entry that changed since
/// the first pass is skipped with a failure outcome and the rest
/// continue, each on its own fresh check.
fn move_validated(
    entries: Vec<(PathBuf, u64)>,
    backend: &dyn TrashBackend,
    validate: &dyn Fn(usize) -> Result<(), String>,
) -> Vec<MoveOutcome> {
    for (index, (path, _)) in entries.iter().enumerate() {
        if let Err(reason) = validate(index) {
            let problem = validation_problem(&reason, path);
            return entries
                .into_iter()
                .map(|(path, bytes)| MoveOutcome {
                    path,
                    bytes,
                    result: Err(problem.clone()),
                })
                .collect();
        }
    }
    entries
        .into_iter()
        .enumerate()
        .map(|(index, (path, bytes))| {
            let result = match validate(index) {
                Ok(()) => backend.trash(&path),
                Err(reason) => Err(validation_problem(&reason, &path)),
            };
            MoveOutcome {
                path,
                bytes,
                result,
            }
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
            touched: 0,
            inspect_only: false,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: EntryId::default(),
        }
    }

    #[cfg(unix)]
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

    // Unix path rules; Windows never reaches personal_name.
    #[cfg(unix)]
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

    // Unix path rules; Windows never reaches personal_name.
    #[cfg(unix)]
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

    #[cfg(not(windows))]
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

    #[cfg(not(windows))]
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

    /// A project folder node as the scan would report it, with a
    /// recorded identity. Tests mutate one field at a time.
    #[cfg(unix)]
    fn node(path: &str, bytes: u64) -> Node {
        let path = PathBuf::from(path);
        Node {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
            bytes,
            files: 2,
            denied: false,
            incomplete: false,
            protected: false,
            modified: 0,
            newest: 0,
            category: None,
            contains_checkout: false,
            identity: EntryId {
                device: 1,
                ino: 2,
                seconds: 3,
                nanos: 4,
            },
            marks: 0,
            is_project: true,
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

    /// Eligibility for a folder under `~/Downloads`, scanned from
    /// there with the map focused there.
    #[cfg(unix)]
    fn eligible_folder(folder: &Node) -> Result<ManualItem, &'static str> {
        let downloads = node("/home/tester/Downloads", 10_000);
        manual_trash_eligibility(
            ManualNode::Folder(folder),
            &[&downloads],
            Path::new("/home/tester/Downloads"),
            Path::new("/home/tester/Downloads"),
            Path::new("/home/tester"),
        )
    }

    #[cfg(unix)]
    #[test]
    fn manual_folder_eligibility_accepts_personal_contents() {
        let folder = node("/home/tester/Downloads/Archive", 5_000);
        let item = eligible_folder(&folder).unwrap();
        assert_eq!(item.path, PathBuf::from("/home/tester/Downloads/Archive"));
        assert_eq!(item.bytes, 5_000);
        assert_eq!(item.identity, folder.identity);
        assert_eq!(item.target, ManualTarget::Folder { files: 2 });

        // A standard home folder's contents are selectable...
        let home = node("/home/tester", 20_000);
        let documents = node("/home/tester/Documents", 9_000);
        let report = node("/home/tester/Documents/report", 4_000);
        let item = manual_trash_eligibility(
            ManualNode::Folder(&report),
            &[&home, &documents],
            Path::new("/home/tester"),
            Path::new("/home/tester"),
            Path::new("/home/tester"),
        )
        .unwrap();
        assert_eq!(item.bytes, 4_000);

        // ...but the standard folder itself never is, even focused
        // from home.
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&documents),
                &[&home],
                Path::new("/home/tester"),
                Path::new("/home/tester"),
                Path::new("/home/tester"),
            ),
            Err(PROTECTED_HINT)
        );
    }

    #[cfg(unix)]
    #[test]
    fn manual_folder_eligibility_refuses_protected_trees() {
        let base = || node("/home/tester/Downloads/Archive", 5_000);

        let mut folder = base();
        folder.marks = MARK_GIT;
        folder.contains_checkout = true;
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "checkout");

        // A checkout nested inside protects the whole folder.
        let mut folder = base();
        folder.contains_checkout = true;
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "nested");

        // A bloat descendant does too (upstream protection propagates).
        let mut folder = base();
        let mut child = node("/home/tester/Downloads/Archive/node_modules", 3_000);
        child.is_project = false;
        child.category = Some(Kind::Node);
        folder.children.push(child);
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "bloat");

        let mut folder = base();
        folder.contains_managed = true;
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "managed");

        let mut folder = base();
        folder.incomplete = true;
        assert_eq!(
            eligible_folder(&folder),
            Err("Leech could not check all contents."),
            "incomplete"
        );

        let folder = node("/home/tester/Downloads/Archive", 0);
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "empty");

        let mut folder = base();
        folder.identity = EntryId::default();
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "no identity");

        // Protected and hidden path components refuse by name, even
        // with a clean-looking tree.
        let folder = node("/home/tester/Downloads/Foo.app", 5_000);
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), ".app");
        let folder = node("/home/tester/Downloads/Library", 5_000);
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "Library");
        let folder = node("/home/tester/Downloads/.hidden", 5_000);
        assert_eq!(eligible_folder(&folder), Err(PROTECTED_HINT), "hidden");
    }

    #[cfg(unix)]
    #[test]
    fn manual_eligibility_refuses_bad_ancestors_and_chains() {
        let folder = node("/home/tester/Downloads/Archive", 5_000);
        let home = Path::new("/home/tester");
        let downloads_path = Path::new("/home/tester/Downloads");

        // An ancestor checkout, system folder, or empty folder blocks
        // everything below it.
        let mutators: [fn(&mut Node); 3] = [
            |ancestor| ancestor.marks = MARK_GIT,
            |ancestor| ancestor.is_project = false,
            |ancestor| ancestor.bytes = 0,
        ];
        for mutate in mutators {
            let mut downloads = node("/home/tester/Downloads", 10_000);
            mutate(&mut downloads);
            assert_eq!(
                manual_trash_eligibility(
                    ManualNode::Folder(&folder),
                    &[&downloads],
                    downloads_path,
                    downloads_path,
                    home,
                ),
                Err(PROTECTED_HINT)
            );
        }

        // The chain must start at the root and end at the parent.
        let downloads = node("/home/tester/Downloads", 10_000);
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&folder),
                &[&downloads],
                Path::new("/home/tester"),
                downloads_path,
                home,
            ),
            Err(PROTECTED_HINT),
            "chain does not start at root"
        );
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&folder),
                &[],
                downloads_path,
                downloads_path,
                home,
            ),
            Err(PROTECTED_HINT),
            "empty chain"
        );
        // Focus must be on the chain and strictly above the node.
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&folder),
                &[&downloads],
                downloads_path,
                Path::new("/home/tester/Documents"),
                home,
            ),
            Err(PROTECTED_HINT),
            "focus off chain"
        );
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&folder),
                &[&downloads],
                downloads_path,
                Path::new("/home/tester/Downloads/Archive"),
                home,
            ),
            Err(PROTECTED_HINT),
            "node is the focus"
        );
        // Outside home entirely.
        let elsewhere = node("/srv/data/Archive", 5_000);
        let srv = node("/srv/data", 10_000);
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::Folder(&elsewhere),
                &[&srv],
                Path::new("/srv/data"),
                Path::new("/srv/data"),
                home,
            ),
            Err(PROTECTED_HINT),
            "outside home"
        );
    }

    #[cfg(unix)]
    fn allocated_of(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;

        fs::symlink_metadata(path).unwrap().blocks() * 512
    }

    /// A real `home/Downloads` tree in a fixture, returning
    /// (fixture root, home, downloads node).
    #[cfg(unix)]
    fn manual_fixture(tag: &str) -> (PathBuf, PathBuf, Node) {
        let root = fixture(tag);
        let home = root.join("home");
        let downloads = home.join("Downloads");
        fs::create_dir_all(&downloads).unwrap();
        let mut downloads_node = node(&downloads.to_string_lossy(), 10_000_000);
        downloads_node.identity = identity_of(&downloads);
        (root, home, downloads_node)
    }

    #[cfg(unix)]
    #[test]
    fn manual_file_eligibility_size_and_identity() {
        let (root, home, downloads) = manual_fixture("manual-file");
        let downloads_path = downloads.path.clone();
        let big = downloads_path.join("big.zip");
        fs::write(&big, vec![7u8; 1_100_000]).unwrap();
        let meta = fs::symlink_metadata(&big).unwrap();
        use std::os::unix::fs::MetadataExt;
        let file = FileNode {
            name: "big.zip".to_string(),
            path: big.clone(),
            bytes: allocated_of(&big),
            modified: u64::try_from(meta.mtime()).unwrap(),
            identity: identity_of(&big),
        };
        assert!(file.bytes >= MANUAL_BIG_FILE_BYTES);
        let item = manual_trash_eligibility(
            ManualNode::File(&file),
            &[&downloads],
            &downloads_path,
            &downloads_path,
            &home,
        )
        .unwrap();
        assert_eq!(item.target, ManualTarget::File);
        assert_eq!(item.identity.ino, meta.ino());
        assert_eq!(revalidate_manual(&item, &home, &[]), Ok(()));

        // Below the big-file threshold: grouped, never selectable.
        let mut small = file.clone();
        small.bytes = MANUAL_BIG_FILE_BYTES - 1;
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&small),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(PROTECTED_HINT)
        );

        // Changed since the scan (size or mtime): refused.
        let mut changed = file.clone();
        changed.bytes += 512;
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&changed),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED)
        );
        let mut changed = file.clone();
        changed.modified += 1;
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&changed),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED)
        );

        // A hard link or a symlink is never a manual file.
        fs::hard_link(&big, downloads_path.join("alias.zip")).unwrap();
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&file),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED),
            "hard link"
        );
        fs::remove_file(downloads_path.join("alias.zip")).unwrap();
        let link = downloads_path.join("link.zip");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        let mut linked = file.clone();
        linked.path = link;
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&linked),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED),
            "symlink"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_never_trashes_and_says_review_in_explorer() {
        let root = Path::new("C:\\scan");
        let it = item(PathBuf::from("C:\\scan\\app\\node_modules"));
        assert!(!can_trash(&it, root));
        assert_eq!(trash_block_reason(&it, root), Some(WINDOWS_REVIEW));
        assert_eq!(
            revalidate(&it, root, Path::new("C:\\Users\\u"), &[]),
            Err(WINDOWS_REVIEW.to_string())
        );
        // The move path surfaces the instruction once per outcome
        // and never calls the backend.
        let backend = FakeBackend::new(Vec::new());
        let outcomes = move_selection(&[&it], root, Path::new("C:\\Users\\u"), &[], &backend);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].result, Err(WINDOWS_REVIEW.to_string()));
        assert!(backend.calls.borrow().is_empty());
    }

    #[test]
    fn manual_selection_conflicts_are_component_wise() {
        let selected = vec![ManualItem {
            path: PathBuf::from("/home/tester/Downloads/Archive"),
            bytes: 5_000,
            identity: EntryId::default(),
            target: ManualTarget::Folder { files: 2 },
        }];
        // Itself, its contents, and its parent all conflict.
        assert!(manual_selection_conflicts(
            &selected,
            Path::new("/home/tester/Downloads/Archive")
        ));
        assert!(manual_selection_conflicts(
            &selected,
            Path::new("/home/tester/Downloads/Archive/inner")
        ));
        assert!(manual_selection_conflicts(
            &selected,
            Path::new("/home/tester/Downloads")
        ));
        // Siblings do not, including a name-prefix sibling.
        assert!(!manual_selection_conflicts(
            &selected,
            Path::new("/home/tester/Downloads/Other")
        ));
        assert!(!manual_selection_conflicts(
            &selected,
            Path::new("/home/tester/Downloads/Archive2")
        ));
    }

    /// A real manually selected folder: `home/Downloads/Archive` with
    /// two files, and the item eligibility would have produced.
    #[cfg(unix)]
    fn manual_folder_item(tag: &str) -> (PathBuf, PathBuf, ManualItem) {
        let (root, home, downloads) = manual_fixture(tag);
        let archive = downloads.path.join("Archive");
        fs::create_dir_all(archive.join("inner")).unwrap();
        fs::write(archive.join("a.mov"), vec![1u8; 10_000]).unwrap();
        fs::write(archive.join("inner/b.mov"), vec![2u8; 20_000]).unwrap();
        let bytes =
            allocated_of(&archive.join("a.mov")) + allocated_of(&archive.join("inner/b.mov"));
        let item = ManualItem {
            path: archive.clone(),
            bytes,
            identity: identity_of(&archive),
            target: ManualTarget::Folder { files: 2 },
        };
        (root, home, item)
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_manual_accepts_unchanged_folder() {
        let (root, home, item) = manual_folder_item("manual-ok");
        assert_eq!(revalidate_manual(&item, &home, &[]), Ok(()));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_manual_refuses_changed_folder_contents() {
        // A new ordinary file changes the totals.
        let (root, home, item) = manual_folder_item("manual-grew");
        fs::write(item.path.join("c.mov"), vec![3u8; 5_000]).unwrap();
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "grew");
        let _ = fs::remove_dir_all(&root);

        // A nested checkout appears (totals unchanged: empty .git).
        let (root, home, item) = manual_folder_item("manual-checkout");
        fs::create_dir_all(item.path.join("inner/.git")).unwrap();
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "checkout");
        let _ = fs::remove_dir_all(&root);

        // A hidden file, counted in the totals, still refuses.
        let (root, home, mut item) = manual_folder_item("manual-hidden");
        let hidden = item.path.join(".secret");
        fs::write(&hidden, vec![4u8; 5_000]).unwrap();
        item.bytes += allocated_of(&hidden);
        item.target = ManualTarget::Folder { files: 3 };
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "hidden");
        let _ = fs::remove_dir_all(&root);

        // A symlink inside, counted in the totals, still refuses.
        let (root, home, mut item) = manual_folder_item("manual-symlink");
        let link = item.path.join("link.mov");
        std::os::unix::fs::symlink(item.path.join("a.mov"), &link).unwrap();
        item.bytes += allocated_of(&link);
        item.target = ManualTarget::Folder { files: 3 };
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "symlink");
        let _ = fs::remove_dir_all(&root);

        // A bloat folder appears beside its marker, totals adjusted.
        let (root, home, mut item) = manual_folder_item("manual-bloat");
        let package = item.path.join("package.json");
        fs::write(&package, b"{}").unwrap();
        let modules = item.path.join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        let dep = modules.join("dep.js");
        fs::write(&dep, vec![5u8; 5_000]).unwrap();
        item.bytes += allocated_of(&package) + allocated_of(&dep);
        item.target = ManualTarget::Folder { files: 4 };
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "bloat");
        let _ = fs::remove_dir_all(&root);

        // Identity no longer matches.
        let (root, home, mut item) = manual_folder_item("manual-identity");
        item.identity.ino += 1;
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "identity");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn revalidate_manual_refuses_checkout_ancestors_and_standard_folders() {
        // A checkout appears in an ancestor between home and target.
        let (root, home, item) = manual_folder_item("manual-ancestor-git");
        fs::create_dir_all(home.join("Downloads/.git")).unwrap();
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "ancestor");
        let _ = fs::remove_dir_all(&root);

        // Home itself becomes a checkout.
        let (root, home, item) = manual_folder_item("manual-home-git");
        fs::create_dir_all(home.join(".git")).unwrap();
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "home");
        let _ = fs::remove_dir_all(&root);

        // The standard folder itself is never a manual target, even
        // with a hand-built item.
        let (root, home, downloads) = manual_fixture("manual-standard");
        let documents = home.join("Documents");
        fs::create_dir_all(&documents).unwrap();
        fs::write(documents.join("a.txt"), vec![1u8; 5_000]).unwrap();
        let item = ManualItem {
            path: documents.clone(),
            bytes: allocated_of(&documents.join("a.txt")),
            identity: identity_of(&documents),
            target: ManualTarget::Folder { files: 1 },
        };
        assert!(revalidate_manual(&item, &home, &[]).is_err(), "Documents");
        let _ = downloads;
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn move_manual_selection_validates_all_and_refuses_overlap() {
        let (root, home, first) = manual_folder_item("manual-move");
        // A second, disjoint folder beside the first.
        let other = home.join("Downloads/Other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("x.mov"), vec![9u8; 8_000]).unwrap();
        let second = ManualItem {
            path: other.clone(),
            bytes: allocated_of(&other.join("x.mov")),
            identity: identity_of(&other),
            target: ManualTarget::Folder { files: 1 },
        };

        let backend = FakeBackend::new(Vec::new());
        let outcomes =
            move_manual_selection(&[first.clone(), second.clone()], &home, &[], &backend);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_ok()));
        assert_eq!(
            *backend.calls.borrow(),
            vec![first.path.clone(), second.path.clone()]
        );

        // One stale item: nothing moves.
        let mut stale = second.clone();
        stale.identity.ino += 1;
        let backend = FakeBackend::new(Vec::new());
        let outcomes = move_manual_selection(&[first.clone(), stale], &home, &[], &backend);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_err()));
        assert!(backend.calls.borrow().is_empty(), "nothing may move");

        // A folder and its contents: refused before any move.
        let inner = ManualItem {
            path: first.path.join("inner"),
            bytes: allocated_of(&first.path.join("inner/b.mov")),
            identity: identity_of(&first.path.join("inner")),
            target: ManualTarget::Folder { files: 1 },
        };
        let backend = FakeBackend::new(Vec::new());
        let outcomes = move_manual_selection(&[first, inner], &home, &[], &backend);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_err()));
        let reason = outcomes[0]
            .result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_default();
        assert!(
            reason.contains("Select the folder or its contents."),
            "{reason}"
        );
        assert!(backend.calls.borrow().is_empty(), "nothing may move");
        let _ = fs::remove_dir_all(&root);
    }

    /// B1: an item changed while an earlier item moves must be
    /// skipped by the per-item revalidation immediately before its
    /// own backend call, not moved on the all-first pass. The fake
    /// backend mutates the second item's folder during the first
    /// move; the third item still moves on its own fresh check.
    #[cfg(unix)]
    #[test]
    fn move_selection_revalidates_each_item_immediately_before_moving_it() {
        struct MutatingBackend {
            calls: RefCell<Vec<PathBuf>>,
            victim: PathBuf,
        }
        impl TrashBackend for MutatingBackend {
            fn trash(&self, path: &Path) -> Result<(), String> {
                let first = self.calls.borrow().is_empty();
                self.calls.borrow_mut().push(path.to_path_buf());
                if first {
                    // A new file inside the victim folder, with the
                    // folder mtime forced forward so the identity
                    // check cannot pass on timestamp granularity.
                    fs::write(self.victim.join("appeared.txt"), b"new").unwrap();
                    use std::ffi::CString;
                    use std::os::unix::ffi::OsStrExt;
                    let c_path = CString::new(self.victim.as_os_str().as_bytes()).unwrap();
                    let times = [
                        libc::timespec {
                            tv_sec: 2_000_000_000,
                            tv_nsec: 0,
                        },
                        libc::timespec {
                            tv_sec: 2_000_000_000,
                            tv_nsec: 0,
                        },
                    ];
                    // SAFETY: c_path and times are valid for the call.
                    let rc = unsafe {
                        libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0)
                    };
                    assert_eq!(rc, 0);
                }
                Ok(())
            }
        }

        let (root, first) = real_item("per-item-first");
        let second_dir = root.join("other/node_modules");
        fs::create_dir_all(&second_dir).unwrap();
        let mut second = item(second_dir);
        second.identity = identity_of(&second.path);
        let third_dir = root.join("third/node_modules");
        fs::create_dir_all(&third_dir).unwrap();
        let mut third = item(third_dir);
        third.identity = identity_of(&third.path);

        let backend = MutatingBackend {
            calls: RefCell::new(Vec::new()),
            victim: second.path.clone(),
        };
        let home = root.join("home");
        let outcomes = move_selection(&[&first, &second, &third], &root, &home, &[], &backend);
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].result, Ok(()));
        // The changed item is skipped, with the exact upstream
        // sentence naming its path, and never reaches the backend.
        assert_eq!(
            outcomes[1].result,
            Err(format!(
                "Selection changed. Review the paths again. {}",
                second.path.display()
            ))
        );
        assert_eq!(outcomes[2].result, Ok(()));
        assert_eq!(
            *backend.calls.borrow(),
            vec![first.path.clone(), third.path.clone()]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// B14: the all-first gate failure is the exact upstream
    /// sentence plus the failing path, on every outcome.
    #[cfg(unix)]
    #[test]
    fn move_selection_validation_failure_names_the_failing_path() {
        let (root, good) = real_item("named-good");
        let other = root.join("other/node_modules");
        fs::create_dir_all(&other).unwrap();
        let mut bad = item(other);
        bad.identity = identity_of(&bad.path);
        bad.identity.ino += 1;

        let backend = FakeBackend::new(Vec::new());
        let home = root.join("home");
        let outcomes = move_selection(&[&good, &bad], &root, &home, &[], &backend);
        let expected = Err(format!(
            "Selection changed. Review the paths again. {}",
            bad.path.display()
        ));
        assert_eq!(outcomes[0].result, expected);
        assert_eq!(outcomes[1].result, expected);
        assert!(backend.calls.borrow().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// B7: the matched/scope predicate is rechecked in the gate, and
    /// a nested draining selection is refused outright.
    #[cfg(unix)]
    #[test]
    fn move_selection_rechecked_matched_scope_and_nested_overlap() {
        let (root, first) = real_item("rechecked-first");
        let other = root.join("other/node_modules");
        fs::create_dir_all(&other).unwrap();
        let mut second = item(other);
        second.identity = identity_of(&second.path);
        let home = root.join("home");

        // Second item outside the current scope: nothing moves.
        let scope = root.join("app");
        let backend = FakeBackend::new(Vec::new());
        let outcomes = move_selection_rechecked(
            &[&first, &second],
            &root,
            &home,
            &[],
            &backend,
            &|item| item.path.starts_with(&scope),
        );
        assert!(outcomes.iter().all(|outcome| outcome.result.is_err()));
        assert!(backend.calls.borrow().is_empty(), "nothing may move");

        // Nested draining items (a folder and one inside it) refuse.
        let inner_dir = first.path.join("inner/node_modules");
        fs::create_dir_all(&inner_dir).unwrap();
        let mut inner = item(inner_dir);
        inner.identity = identity_of(&inner.path);
        // Creating the inner folder changed the outer identity;
        // refresh it so overlap, not staleness, is the refusal.
        let mut outer = first.clone();
        outer.identity = identity_of(&outer.path);
        let backend = FakeBackend::new(Vec::new());
        let outcomes = move_selection(&[&outer, &inner], &root, &home, &[], &backend);
        assert!(outcomes.iter().all(|outcome| outcome.result.is_err()));
        assert_eq!(
            outcomes[0].result,
            Err("Select the folder or its contents.".to_string())
        );
        assert!(backend.calls.borrow().is_empty(), "nothing may move");
        let _ = fs::remove_dir_all(&root);
    }

    /// B2: a large file whose scan identity was withheld (zero
    /// device or inode — clones, dataless, mounted) is refused at
    /// selection; the live identity is never captured as a fallback.
    #[cfg(unix)]
    #[test]
    fn manual_file_zero_recorded_identity_is_refused() {
        let (root, home, downloads) = manual_fixture("manual-zero-id");
        let downloads_path = downloads.path.clone();
        let big = downloads_path.join("big.zip");
        fs::write(&big, vec![7u8; 1_100_000]).unwrap();
        let meta = fs::symlink_metadata(&big).unwrap();
        use std::os::unix::fs::MetadataExt;
        let file = FileNode {
            name: "big.zip".to_string(),
            path: big.clone(),
            bytes: allocated_of(&big),
            modified: u64::try_from(meta.mtime()).unwrap(),
            identity: EntryId::default(),
        };
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&file),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED),
            "zero identity"
        );
        // Half-zero is still withheld.
        let mut half = file.clone();
        half.identity = identity_of(&big);
        half.identity.ino = 0;
        assert_eq!(
            manual_trash_eligibility(
                ManualNode::File(&half),
                &[&downloads],
                &downloads_path,
                &downloads_path,
                &home,
            ),
            Err(CHANGED),
            "zero inode"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// B10: a configured Linux cleanup root refuses manual selection
    /// at eligibility time, not only at move time.
    #[cfg(target_os = "linux")]
    #[test]
    fn manual_eligibility_checks_linux_cleanup_roots() {
        let folder = node("/home/tester/Downloads/Archive", 5_000);
        let downloads = node("/home/tester/Downloads", 10_000);
        let extra = vec![PathBuf::from("/home/tester/Downloads/Archive")];
        assert_eq!(
            manual_trash_eligibility_with_roots(
                ManualNode::Folder(&folder),
                &[&downloads],
                Path::new("/home/tester/Downloads"),
                Path::new("/home/tester/Downloads"),
                Path::new("/home/tester"),
                &extra,
            ),
            Err("Managed data. Use the package manager for cleanup.")
        );
    }

    /// B19: a relative path never reaches the Trash backend; engine
    /// revalidation refuses it before any identity check.
    #[cfg(unix)]
    #[test]
    fn revalidate_rejects_relative_path() {
        let it = item(PathBuf::from("app/node_modules"));
        assert_eq!(
            revalidate(&it, Path::new("/scan"), Path::new("/home/tester"), &[]),
            Err(UNSAFE_PATH.to_string())
        );
    }

    /// B5: the dataless flag value and the fail-closed helper.
    #[cfg(target_os = "macos")]
    #[test]
    fn dataless_flag_and_helper() {
        assert_eq!(SF_DATALESS, 0x4000_0000);
        let (root, item) = real_item("dataless");
        assert!(!dataless(&item.path, item.identity));
        // A vanished entry cannot prove it is not dataless.
        assert!(dataless(&root.join("gone"), item.identity));
        let _ = fs::remove_dir_all(&root);
    }
}
