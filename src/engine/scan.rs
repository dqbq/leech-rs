//! Parallel directory scan producing a sized tree, ported in spirit from
//! upstream `scan.blood` / `disk.blood`.
//!
//! Semantics kept from upstream:
//! - sizes are allocated blocks (`st_blocks * 512`) on Unix, logical
//!   file lengths on Windows (upstream's `--time` disclaimer there);
//! - mounted subdirectories are skipped and mark their ancestors
//!   incomplete: a different device than the root, or a `statx`
//!   `STATX_ATTR_MOUNT_ROOT` attribute, which also catches same-device
//!   bind mounts;
//! - directory symlinks are not followed;
//! - hard-linked files are counted once;
//! - unreadable folders count as `denied` ("private" in `--time` output)
//!   and mark ancestors incomplete;
//! - folders are classified as bloat by [`super::classify`]; descendants
//!   of a bloat folder are "inside" it and never become separate items;
//! - a git checkout is never bloat, and neither is a bare repository;
//! - on Windows, reparse points, offline items and cloud placeholders
//!   that would need a recall are skipped (upstream `win_skip`), as
//!   are `$Recycle.Bin` and `System Volume Information`; a skipped
//!   entry marks its parent incomplete, never counts as a file.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::cargo::configured_target;
#[cfg(windows)]
use super::classify::windows_project_root;
use super::classify::{
    Cleanup, KINDS, Kind, MARK_BARE, MARK_CACHE_TAG, MARK_CARGO, MARK_GIT, classify,
    holds_projects, mark_of,
};
#[cfg(target_os = "linux")]
use super::classify::{linux_cleanup, linux_cleanup_start, linux_extra_roots};
use super::worktrees::linked_gitdir;

#[derive(Debug, Clone)]
pub struct FileNode {
    #[allow(dead_code)]
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: u64,
    /// Identity of this file at scan time (upstream `file_ids`), for
    /// manual-cleanup revalidation. Recorded on Unix from the same
    /// metadata the size came from; the default (zero) identity
    /// elsewhere, which never revalidates.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub identity: EntryId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Project,
    System,
    Bloat,
    Inside,
    ManagedData,
}

/// Identity of a directory entry at scan time (upstream `EntryId`):
/// device, inode and modification time. Trash revalidation compares
/// all four without following a replacement symlink, so a folder that
/// was swapped after the scan is never moved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryId {
    pub device: u64,
    pub ino: u64,
    pub seconds: u64,
    pub nanos: u32,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub path: PathBuf,
    /// Subtree total of allocated file bytes.
    pub bytes: u64,
    /// Regular files in the subtree.
    pub files: u64,
    /// This folder itself could not be read.
    pub denied: bool,
    /// This folder or a descendant was denied or skipped (mount).
    #[allow(dead_code)]
    pub incomplete: bool,
    pub modified: u64,
    pub newest: u64,
    pub category: Option<Kind>,
    /// A git checkout exists somewhere in this subtree.
    pub contains_checkout: bool,
    /// Identity of this folder at scan time, for trash revalidation.
    pub identity: EntryId,
    /// Marker bits found in this folder (upstream `marks`).
    pub marks: u16,
    /// Projects can live here (upstream role PROJECT).
    pub is_project: bool,
    /// A valid CACHEDIR.TAG sits in this folder.
    pub cache_tag: bool,
    /// A linked git worktree (`.git` file into `worktrees/`).
    pub linked: bool,
    /// The gitdir a linked worktree points at.
    pub gitdir: Option<PathBuf>,
    /// Linux managed tree root: measured, inspect-only, never trash.
    pub inspect_only: bool,
    /// Inside (or the root of) a managed/protected Linux tree.
    pub managed_data: bool,
    /// This folder or a descendant is managed/protected data.
    #[allow(dead_code)]
    pub contains_managed: bool,
    /// A configured Cargo target (renamed cache item).
    pub configured: bool,
    pub children: Vec<Node>,
    /// Loose (non-directory) entries directly in this folder, largest first.
    pub loose: Vec<FileNode>,
}

impl Node {
    /// Bloat bytes in this subtree (topmost classified folders only).
    pub fn bloat_bytes(&self) -> u64 {
        if self.category.is_some() {
            return self.bytes;
        }
        self.children.iter().map(|c| c.bloat_bytes()).sum()
    }

    pub fn dir_count(&self) -> u64 {
        1 + self.children.iter().map(|c| c.dir_count()).sum::<u64>()
    }

    /// Upstream node count: folders plus files of at least 1 MB,
    /// which get their own tile.
    pub fn node_count(&self) -> u64 {
        let big = self.loose.iter().filter(|f| f.bytes >= 1_000_000).count() as u64;
        self.dir_count()
            + big
            + self
                .children
                .iter()
                .map(|c| c.node_count() - c.dir_count())
                .sum::<u64>()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Sum {
    pub bytes: u64,
    pub count: u64,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    #[allow(dead_code)]
    pub name: String,
    pub kind: Kind,
    pub bytes: u64,
    pub newest: u64,
    /// Managed tree: review only, never moved to Trash.
    pub inspect_only: bool,
    /// Configured Cargo target; may be shared between projects.
    pub configured: bool,
    /// The scan of this folder was incomplete.
    pub incomplete: bool,
    /// A managed/protected tree sits inside this folder.
    pub contains_managed: bool,
    /// Identity of the folder at scan time.
    pub identity: EntryId,
}

#[derive(Debug, Clone)]
pub struct Disk {
    pub root: Node,
    pub files: u64,
    pub denied: u64,
    /// Folder nodes including the root (upstream `--time` "nodes").
    pub nodes: u64,
    pub items: Vec<Item>,
    pub sums: [Sum; 15],
    pub bloat_bytes: u64,
    /// Linked git worktrees found (upstream `--time` count).
    pub linked_worktrees: u64,
    /// The scan was cancelled before it finished; totals are partial.
    #[allow(dead_code)]
    pub cancelled: bool,
}

/// Progress snapshots of a scan in flight: a partial [`Disk`] whose
/// totals only grow towards the final result.
pub type ProgressFn = Arc<dyn Fn(Disk) + Send + Sync>;

struct Context {
    root_dev: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    seen_links: Mutex<HashSet<(u64, u64)>>,
    cancel: Arc<AtomicBool>,
    progress: Option<ProgressFn>,
    /// Configured Linux manager roots (CARGO_HOME, Flatpak dirs…).
    #[cfg(target_os = "linux")]
    extra_roots: Vec<PathBuf>,
}

impl Context {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[cfg(unix)]
fn allocated(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}
#[cfg(not(unix))]
fn allocated(meta: &fs::Metadata) -> u64 {
    meta.len()
}

#[cfg(unix)]
fn device(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.dev()
}
#[cfg(not(unix))]
fn device(_meta: &fs::Metadata) -> u64 {
    0
}

fn entry_id(path: &Path) -> EntryId {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return EntryId::default();
    };
    entry_id_of(&meta)
}

/// The identity a metadata record carries: device, inode and
/// modification time on Unix, the never-matching default elsewhere.
fn entry_id_of(meta: &fs::Metadata) -> EntryId {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        EntryId {
            device: meta.dev(),
            ino: meta.ino(),
            seconds: meta.mtime().max(0) as u64,
            nanos: meta.mtime_nsec().clamp(0, 999_999_999) as u32,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        EntryId::default()
    }
}

/// Upstream `win_skip`: skip reparse points (symlinks, junctions,
/// mount points), offline items and cloud placeholders that require
/// a recall (`FILE_ATTRIBUTE_OFFLINE`, `RECALL_ON_OPEN`,
/// `RECALL_ON_DATA_ACCESS`, `REPARSE_POINT`). Following any of them
/// would double-count, leave the volume, or download the file.
/// Compiled on other platforms only for its test, hence the cfg.
#[cfg(any(windows, test))]
fn win_skip(attrs: u32) -> bool {
    attrs & 0x0044_1400 != 0
}

/// Upstream `win_skip_name`: volume folders a Windows scan omits
/// without enumerating their contents, matched ASCII
/// case-insensitively at any depth, as upstream does.
#[cfg(any(windows, test))]
fn win_skip_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("$Recycle.Bin")
        || name.eq_ignore_ascii_case("System Volume Information")
}

fn modified_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The fixed 43-byte CACHEDIR.TAG header. Only the header is
/// significant. See <https://bford.info/cachedir/>.
pub const CACHE_TAG_HEADER: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `bytes` starts with the CACHEDIR.TAG signature.
pub fn valid_cache_tag_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= CACHE_TAG_HEADER.len() && &bytes[..CACHE_TAG_HEADER.len()] == CACHE_TAG_HEADER
}

/// Whether the CACHEDIR.TAG at `path` is a regular file carrying the
/// signature. A directory, symlink target swap or truncated file with
/// that name does not make its folder a cache (upstream `valid_cache_tag`).
fn valid_cache_tag(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {}
        _ => return false,
    }
    let mut buf = [0u8; 43];
    file.read_exact(&mut buf).is_ok() && valid_cache_tag_bytes(&buf)
}

/// `STATX_ATTR_MOUNT_ROOT`: this directory is the root of a mount,
/// including a same-device bind mount a device comparison cannot see.
#[cfg(target_os = "linux")]
fn is_mount_root(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
    const AT_STATX_DONT_SYNC: libc::c_int = 0x4000;
    const STATX_BASIC_STATS: libc::c_uint = 0x0000_07ff;
    // struct statx is 256 bytes; `attributes` is the u64 at offset 8
    // (after mask: u32 and blksize: u32).
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut buf = [0u8; 256];
    // SAFETY: c_path is NUL-terminated, buf is a valid 256-byte
    // statx buffer for the duration of the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW | AT_STATX_DONT_SYNC,
            STATX_BASIC_STATS,
            buf.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return false; // old kernel / restricted: device check still applies
    }
    let attributes = u64::from_ne_bytes(buf[8..16].try_into().unwrap_or([0; 8]));
    attributes & STATX_ATTR_MOUNT_ROOT != 0
}

#[cfg(not(target_os = "linux"))]
fn is_mount_root(_path: &Path) -> bool {
    false
}

/// Scan `root` (must exist and be a directory) into a [`Disk`].
pub fn scan(root: &Path) -> Disk {
    scan_with(root, Arc::new(AtomicBool::new(false)), None)
}

/// Scan with cancellation and live progress. Setting `cancel` stops
/// the walk at the next folder boundary; the returned [`Disk`] then
/// has `cancelled` set and partial totals. `progress`, when given,
/// receives a partial [`Disk`] snapshot as each top-level folder
/// finishes (throttled), so a UI can draw the map while scanning.
pub fn scan_with(root: &Path, cancel: Arc<AtomicBool>, progress: Option<ProgressFn>) -> Disk {
    // Linux: resolve the root through any parent symlink so managed
    // data is recognized even through aliases (upstream Scan.run).
    // When resolution fails the scan still shows sizes, but offers no
    // Trash: the root is treated as protected.
    #[cfg(target_os = "linux")]
    let (root_owned, root_cleanup, extra_roots) = {
        let extra = linux_extra_roots();
        match fs::canonicalize(root) {
            Ok(resolved) => {
                let mut cleanup = linux_cleanup_start(&resolved, &extra);
                if cleanup == Cleanup::Normal {
                    cleanup = linux_cleanup_start(root, &extra);
                }
                (resolved, cleanup, extra)
            }
            Err(_) => {
                let mut cleanup = linux_cleanup_start(root, &extra);
                if cleanup == Cleanup::Normal {
                    cleanup = Cleanup::Protected;
                }
                (root.to_path_buf(), cleanup, extra)
            }
        }
    };
    #[cfg(not(target_os = "linux"))]
    let (root_owned, root_cleanup) = (root.to_path_buf(), Cleanup::Normal);
    let root = root_owned.as_path();
    let root_meta = fs::metadata(root).ok();
    let ctx = Context {
        root_dev: root_meta.as_ref().map(device).unwrap_or(0),
        seen_links: Mutex::new(HashSet::new()),
        cancel,
        progress,
        #[cfg(target_os = "linux")]
        extra_roots,
    };
    let root_str = root.to_string_lossy();
    // Upstream judges the root by every component on Windows
    // (`windows_project_root`); elsewhere a hidden or Library
    // component anywhere in the path makes it a system root.
    #[cfg(windows)]
    let root_project = windows_project_root(root);
    #[cfg(not(windows))]
    let root_project = !root_str.contains("/.") && !root_str.contains("/Library");
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root_str.clone().into_owned());
    let tree = scan_dir(
        root,
        &name,
        "",
        "",
        0,
        root_project,
        false,
        true,
        0,
        root_cleanup,
        &ctx,
    );
    let mut disk = build_disk(tree, ctx.cancelled());
    apply_configured_targets(&mut disk);
    disk
}

/// Rename cache items that are a project's configured Cargo target
/// (`build.target-dir`) to Rust builds. Only items that survived the
/// scan with a valid CACHEDIR.TAG are renamed; the declared path is
/// never opened (upstream `Disk.finish`).
fn apply_configured_targets(disk: &mut Disk) {
    fn collect(node: &Node, projects: &mut Vec<PathBuf>, tags: &mut HashSet<PathBuf>) {
        if node.cache_tag {
            tags.insert(node.path.clone());
        }
        if node.is_project
            && node.marks & MARK_CARGO != 0
            && node.marks & MARK_BARE != MARK_BARE
            && !node.incomplete
            && !node.managed_data
        {
            projects.push(node.path.clone());
        }
        for child in &node.children {
            collect(child, projects, tags);
        }
    }
    let mut projects = Vec::new();
    let mut tags = HashSet::new();
    collect(&disk.root, &mut projects, &mut tags);
    if projects.is_empty() {
        return;
    }
    let targets: HashSet<PathBuf> = projects
        .iter()
        .filter_map(|project| configured_target(project))
        .collect();
    if targets.is_empty() {
        return;
    }
    for item in &mut disk.items {
        if item.kind == Kind::Caches && tags.contains(&item.path) && targets.contains(&item.path) {
            item.kind = Kind::Rust;
            item.configured = true;
            let caches = &mut disk.sums[Kind::Caches.index()];
            caches.bytes = caches.bytes.saturating_sub(item.bytes);
            caches.count = caches.count.saturating_sub(1);
            let rust = &mut disk.sums[Kind::Rust.index()];
            rust.bytes += item.bytes;
            rust.count += 1;
        }
    }
}

/// Assemble a [`Disk`] (items, sums, totals) from a scanned tree.
/// Also used for partial progress snapshots.
fn build_disk(tree: Node, cancelled: bool) -> Disk {
    let mut disk = Disk {
        files: tree.files,
        denied: count_denied(&tree),
        nodes: tree.node_count(),
        items: Vec::new(),
        sums: [Sum::default(); 15],
        bloat_bytes: 0,
        linked_worktrees: 0,
        cancelled,
        root: tree,
    };
    collect_items(&disk.root, false, &mut disk.items);
    disk.items.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    disk.linked_worktrees = disk
        .items
        .iter()
        .filter(|item| item.kind == Kind::Tree)
        .count() as u64;
    // Bloat total counts topmost non-worktree items once: a managed
    // tree inside the Trash is listed, but its bytes already sit in
    // the Trash item (upstream Disk.measure).
    let mut counted: Vec<&Path> = Vec::new();
    for item in &disk.items {
        if item.kind == Kind::Tree {
            continue;
        }
        let sum = &mut disk.sums[item.kind.index()];
        sum.bytes += item.bytes;
        sum.count += 1;
        if !counted.iter().any(|path| item.path.starts_with(path)) {
            disk.bloat_bytes += item.bytes;
            counted.push(&item.path);
        }
    }
    disk
}

fn count_denied(node: &Node) -> u64 {
    (node.denied as u64) + node.children.iter().map(count_denied).sum::<u64>()
}

fn item_of(node: &Node, kind: Kind) -> Item {
    Item {
        path: node.path.clone(),
        name: node.name.clone(),
        kind,
        bytes: node.bytes,
        newest: node.newest,
        inspect_only: node.inspect_only,
        configured: node.configured,
        incomplete: node.incomplete,
        contains_managed: node.contains_managed,
        identity: node.identity,
    }
}

/// Gather cleanup candidates. `inside_trash` keeps only review-only
/// items (managed trees, worktrees) visible inside the Trash itself.
fn collect_items(node: &Node, inside_trash: bool, out: &mut Vec<Item>) {
    if node.inspect_only {
        // Managed tree root: measured once, never offered for cleanup,
        // and its contents are not separate items.
        out.push(item_of(node, Kind::Packages));
        return;
    }
    if let Some(kind) = node.category {
        if kind.drains() && (node.contains_checkout || node.contains_managed || node.incomplete) {
            // Protect checkouts, worktrees and managed installs inside
            // generic caches; the enclosing cache is not suggested,
            // but review-only items inside it stay visible.
            for child in &node.children {
                collect_items(child, inside_trash, out);
            }
            return;
        }
        if !inside_trash {
            out.push(item_of(node, kind));
        }
        if kind == Kind::Trash {
            // Leech never moves the Trash itself, so its contents must
            // not hide a managed tree or worktree inside it.
            for child in &node.children {
                collect_items(child, true, out);
            }
        }
        return; // descendants are inside this item
    }
    if node.linked && node.bytes > 0 {
        out.push(item_of(node, Kind::Tree));
    }
    for child in &node.children {
        collect_items(child, inside_trash, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_dir(
    path: &Path,
    name: &str,
    parent: &str,
    grand: &str,
    beside_marks: u16,
    parent_project: bool,
    inside: bool,
    is_root: bool,
    depth: usize,
    cleanup: Cleanup,
    ctx: &Context,
) -> Node {
    let mut node = Node {
        name: name.to_string(),
        path: path.to_path_buf(),
        bytes: 0,
        files: 0,
        denied: false,
        incomplete: false,
        modified: fs::metadata(path).map(|m| modified_secs(&m)).unwrap_or(0),
        newest: 0,
        category: None,
        contains_checkout: false,
        identity: entry_id(path),
        marks: 0,
        is_project: false,
        cache_tag: false,
        linked: false,
        gitdir: None,
        inspect_only: cleanup == Cleanup::Managed,
        managed_data: cleanup != Cleanup::Normal,
        contains_managed: cleanup != Cleanup::Normal,
        configured: false,
        children: Vec::new(),
        loose: Vec::new(),
    };
    node.newest = node.modified;
    if ctx.cancelled() {
        node.incomplete = true;
        return node;
    }
    // A reparse/offline folder itself is never enumerated (upstream
    // `list_windows` checks the folder before listing it): denied,
    // so the parent — or the `--time` private count — says so.
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(meta) = fs::symlink_metadata(path)
            && win_skip(meta.file_attributes())
        {
            node.denied = true;
            node.incomplete = true;
            return node;
        }
    }

    let entries: Vec<fs::DirEntry> = match fs::read_dir(path) {
        Ok(read) => read.filter_map(|e| e.ok()).collect(),
        Err(_) => {
            node.denied = true;
            node.incomplete = true;
            return node;
        }
    };

    // Marker files in this folder decide what it and its children are.
    // Inside managed data the generic rules never apply (upstream
    // suppresses marks there), so a GPUCache in the Nix store is not
    // a separate cache item.
    let mut own_marks: u16 = 0;
    if cleanup == Cleanup::Normal {
        for entry in &entries {
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            let regular = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            let mark = mark_of(&entry_name, regular);
            // A CACHEDIR.TAG only counts with its signature verified;
            // the name alone (or a directory with that name) is not a cache.
            if mark == MARK_CACHE_TAG {
                if regular && valid_cache_tag(&entry.path()) {
                    node.cache_tag = true;
                } else {
                    continue;
                }
            }
            if mark == MARK_GIT
                && regular
                && let Some(gitdir) = linked_gitdir(path)
            {
                node.linked = true;
                node.gitdir = Some(gitdir);
            }
            own_marks |= mark;
        }
    }
    node.marks = own_marks;

    let role = if cleanup != Cleanup::Normal {
        if cleanup == Cleanup::Managed {
            node.category = Some(Kind::Packages);
        }
        Role::ManagedData
    } else if is_root {
        if parent_project {
            Role::Project
        } else {
            Role::System
        }
    } else if inside {
        Role::Inside
    } else if own_marks & MARK_BARE == MARK_BARE {
        Role::System
    } else if own_marks & MARK_GIT != 0 {
        Role::Project
    } else if let Some(kind) =
        classify(name, parent, grand, own_marks, beside_marks, parent_project)
    {
        node.category = Some(kind);
        Role::Bloat
    } else if holds_projects(name, own_marks, parent_project) {
        Role::Project
    } else {
        Role::System
    };
    let child_project = role == Role::Project;
    node.is_project = child_project;
    let child_inside = matches!(role, Role::Bloat | Role::Inside);

    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in &entries {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        // Windows: reparse/offline/recall entries and the volume
        // system folders are omitted entirely — not counted, not
        // recursed into — and the parent is marked incomplete so
        // its total never claims to be the whole folder. Attributes
        // come from the entry's own metadata (no link followed).
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            match entry.metadata() {
                Ok(meta) if win_skip(meta.file_attributes()) || win_skip_name(&entry_name) => {
                    node.incomplete = true;
                    continue;
                }
                Ok(_) => {}
                Err(_) => {
                    node.incomplete = true;
                    continue;
                }
            }
        }
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            subdirs.push((entry_name, entry_path));
            continue;
        }
        // Loose entry: regular file, symlink (never followed), or other.
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut bytes = allocated(&meta);
        node.files += 1; // upstream counts every non-directory entry
        if file_type.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() > 1 {
                    let key = (meta.dev(), meta.ino());
                    let mut seen = ctx.seen_links.lock().unwrap();
                    if !seen.insert(key) {
                        bytes = 0; // hard link already counted
                    }
                }
            }
        }
        let modified = modified_secs(&meta);
        node.newest = node.newest.max(modified);
        node.bytes += bytes;
        node.loose.push(FileNode {
            name: entry_name,
            path: entry_path,
            bytes,
            modified,
            identity: entry_id_of(&meta),
        });
    }

    // Recurse into subdirectories; fan out near the top of the tree.
    let scan_child = |child_name: &String, child_path: &PathBuf| -> Node {
        let child_meta = fs::metadata(child_path).ok();
        if let Some(meta) = &child_meta
            && ((ctx.root_dev != 0 && device(meta) != ctx.root_dev) || is_mount_root(child_path))
        {
            // Mounted subdirectory: skip it, mark incomplete.
            return Node {
                name: child_name.clone(),
                path: child_path.clone(),
                bytes: 0,
                files: 0,
                denied: false,
                incomplete: true,
                modified: modified_secs(meta),
                newest: modified_secs(meta),
                category: None,
                contains_checkout: false,
                identity: entry_id(child_path),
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
            };
        }
        let child_cleanup = if cleanup != Cleanup::Normal {
            Cleanup::Protected // nested inside managed/protected data
        } else {
            #[cfg(target_os = "linux")]
            {
                linux_cleanup(child_path, &ctx.extra_roots)
            }
            #[cfg(not(target_os = "linux"))]
            {
                Cleanup::Normal
            }
        };
        scan_dir(
            child_path,
            child_name,
            name,
            parent,
            own_marks,
            child_project,
            child_inside,
            false,
            depth + 1,
            child_cleanup,
            ctx,
        )
    };

    if depth == 0 && ctx.progress.is_some() {
        // Live drawing: scan top-level folders one by one (each still
        // fans out internally) and publish a partial snapshot as they
        // land, so the map grows instead of appearing all at once.
        let progress = ctx.progress.clone().expect("checked above");
        let mut last_emit = Instant::now() - Duration::from_millis(200);
        emit_snapshot(&node, own_marks, &progress);
        for (index, (child_name, child_path)) in subdirs.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            node.children.push(scan_child(child_name, child_path));
            let last = index + 1 == subdirs.len();
            if last || last_emit.elapsed() >= Duration::from_millis(100) {
                emit_snapshot(&node, own_marks, &progress);
                last_emit = Instant::now();
            }
        }
    } else if depth < 2 && subdirs.len() > 1 {
        let children: Vec<Node> = std::thread::scope(|scope| {
            let handles: Vec<_> = subdirs
                .iter()
                .map(|(child_name, child_path)| scope.spawn(|| scan_child(child_name, child_path)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("scan worker panicked"))
                .collect()
        });
        node.children = children;
    } else {
        node.children = subdirs
            .iter()
            .map(|(child_name, child_path)| scan_child(child_name, child_path))
            .collect();
    }

    node.contains_checkout =
        own_marks & MARK_GIT != 0 || node.children.iter().any(|c| c.contains_checkout);
    node.contains_managed = node.managed_data || node.children.iter().any(|c| c.contains_managed);
    for child in &node.children {
        node.bytes += child.bytes;
        node.files += child.files;
        node.newest = node.newest.max(child.newest);
        if child.incomplete {
            node.incomplete = true;
        }
    }
    node.children
        .sort_by_key(|child| std::cmp::Reverse(child.bytes));
    node.loose.sort_by_key(|file| std::cmp::Reverse(file.bytes));
    node
}

/// Publish a partial [`Disk`] from the root node scanned so far.
/// Totals are recomputed from the loose files plus finished children,
/// so they only grow towards the final scan.
fn emit_snapshot(root: &Node, own_marks: u16, progress: &ProgressFn) {
    let mut partial = root.clone();
    partial.bytes = partial.loose.iter().map(|f| f.bytes).sum::<u64>()
        + partial.children.iter().map(|c| c.bytes).sum::<u64>();
    partial.files =
        partial.loose.len() as u64 + partial.children.iter().map(|c| c.files).sum::<u64>();
    partial.newest = partial
        .children
        .iter()
        .map(|c| c.newest)
        .chain(partial.loose.iter().map(|f| f.modified))
        .max()
        .unwrap_or(partial.modified)
        .max(partial.modified);
    partial.incomplete = partial.denied || partial.children.iter().any(|c| c.incomplete);
    partial.contains_checkout =
        own_marks & MARK_GIT != 0 || partial.children.iter().any(|c| c.contains_checkout);
    partial.contains_managed =
        partial.managed_data || partial.children.iter().any(|c| c.contains_managed);
    partial
        .children
        .sort_by_key(|child| std::cmp::Reverse(child.bytes));
    progress(build_disk(partial, false));
}

/// Kinds in upstream order, for `--time` summary lines.
pub fn kinds_in_order() -> &'static [Kind; 15] {
    &KINDS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture(tag: &str) -> PathBuf {
        // On Windows %TEMP% sits under AppData, which
        // `windows_project_root` rightly treats as a system tree:
        // fixtures there would classify nothing as bloat. Build
        // them under the working directory instead.
        #[cfg(windows)]
        let base = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        #[cfg(not(windows))]
        let base = std::env::temp_dir();
        let dir = base.join(format!("leech-rs-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn scan_totals_and_categories() {
        let root = fixture("totals");
        // A node project with node_modules, a Rust project with target,
        // and a plain folder. Mirrors the upstream smoke sample.
        write_file(&root.join("app/package.json"), 2);
        write_file(&root.join("app/node_modules/pkg/bundle.js"), 2_000_000);
        write_file(&root.join("proj/Cargo.toml"), 10);
        write_file(&root.join("proj/target/build"), 65_536);
        write_file(&root.join("docs/readme.txt"), 100);

        let disk = scan(&root);
        assert_eq!(disk.files, 5);
        assert_eq!(disk.denied, 0);
        // root + app + node_modules + pkg + proj + target + docs,
        // plus bundle.js (>= 1 MB) as its own node
        assert_eq!(disk.nodes, 8);
        assert!(disk.root.bytes >= 2_065_648, "bytes {}", disk.root.bytes);
        assert_eq!(disk.items.len(), 2);
        assert_eq!(disk.sums[Kind::Node.index()].count, 1);
        assert_eq!(disk.sums[Kind::Rust.index()].count, 1);
        assert!(disk.sums[Kind::Node.index()].bytes >= 2_000_000);
        assert!(disk.bloat_bytes >= 2_065_536);
        // Largest item first.
        assert_eq!(disk.items[0].kind, Kind::Node);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_bloat_is_one_item() {
        let root = fixture("nested");
        write_file(&root.join("app/package.json"), 2);
        write_file(&root.join("app/node_modules/dep/package.json"), 2);
        write_file(&root.join("app/node_modules/dep/node_modules/x.js"), 10_000);
        let disk = scan(&root);
        assert_eq!(disk.items.len(), 1);
        assert_eq!(disk.items[0].kind, Kind::Node);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_checkout_is_never_bloat() {
        let root = fixture("git");
        write_file(&root.join("target/.git/HEAD"), 10);
        write_file(&root.join("Cargo.toml"), 10);
        write_file(&root.join("target/file.bin"), 10_000);
        let disk = scan(&root);
        assert!(disk.items.is_empty(), "items {:?}", disk.items);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dirs_are_not_followed() {
        let root = fixture("symlink");
        write_file(&root.join("real/big.bin"), 50_000);
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let disk = scan(&root);
        // Upstream counts every non-directory entry as a file, symlink
        // included; its target's bytes are not counted again.
        assert_eq!(disk.files, 2);
        assert!(disk.root.bytes < 100_000, "bytes {}", disk.root.bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_skip_rules() {
        // Reparse point, offline, recall-on-open, recall-on-data-access.
        for attrs in [0x400u32, 0x1000, 0x0004_0000, 0x0040_0000] {
            assert!(win_skip(attrs), "{attrs:#x}");
            assert!(win_skip(attrs | 0x10), "directory bit too: {attrs:#x}");
        }
        // Ordinary file, directory, hidden, system, archive: scanned.
        for attrs in [0u32, 0x10, 0x02, 0x04, 0x20, 0x16] {
            assert!(!win_skip(attrs), "{attrs:#x}");
        }
        for name in [
            "$Recycle.Bin",
            "$recycle.bin",
            "$RECYCLE.BIN",
            "System Volume Information",
            "system volume information",
        ] {
            assert!(win_skip_name(name), "{name}");
        }
        for name in ["Recycle.Bin", "$Recycle.Bin2", "System Volume", "proj"] {
            assert!(!win_skip_name(name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn loose_files_carry_scan_identity() {
        let root = fixture("identity");
        write_file(&root.join("big.bin"), 50_000);
        let disk = scan(&root);
        let file = &disk.root.loose[0];
        assert_ne!(file.identity.device, 0);
        assert_ne!(file.identity.ino, 0);
        assert_eq!(file.identity.seconds, file.modified);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_tag_signature() {
        assert!(valid_cache_tag_bytes(CACHE_TAG_HEADER));
        assert!(valid_cache_tag_bytes(
            b"Signature: 8a477f597d28d172789f06886806bc55\n# comment\n"
        ));
        assert!(!valid_cache_tag_bytes(b"Signature: deadbeef"));
        assert!(!valid_cache_tag_bytes(b"Sig"));
        assert!(!valid_cache_tag_bytes(b""));
    }

    #[test]
    fn cache_tag_must_be_valid_to_classify() {
        let root = fixture("cachetag");
        // Valid tag: the folder is an app cache.
        fs::create_dir_all(root.join("valid")).unwrap();
        fs::write(root.join("valid/CACHEDIR.TAG"), CACHE_TAG_HEADER).unwrap();
        write_file(&root.join("valid/data.bin"), 10_000);
        // Invalid tag, short tag and a directory with the name: no.
        write_file(&root.join("invalid/CACHEDIR.TAG"), 100);
        write_file(&root.join("invalid/data.bin"), 10_000);
        fs::create_dir_all(root.join("directory/CACHEDIR.TAG")).unwrap();
        write_file(&root.join("directory/data.bin"), 10_000);

        let disk = scan(&root);
        assert_eq!(disk.items.len(), 1, "items {:?}", disk.items);
        assert_eq!(disk.items[0].kind, Kind::Caches);
        assert_eq!(disk.items[0].name, "valid");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_scan_returns_partial() {
        let root = fixture("cancel");
        write_file(&root.join("app/big.bin"), 50_000);
        let cancel = Arc::new(AtomicBool::new(true));
        let disk = scan_with(&root, cancel, None);
        assert!(disk.cancelled);
        assert_eq!(disk.root.bytes, 0);
        assert!(disk.root.incomplete);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn progress_snapshots_grow_to_final() {
        let root = fixture("progress");
        write_file(&root.join("a/one.bin"), 30_000);
        write_file(&root.join("b/two.bin"), 40_000);
        write_file(&root.join("loose.bin"), 10_000);
        let snapshots: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = snapshots.clone();
        let progress: ProgressFn = Arc::new(move |disk: Disk| {
            seen.lock().unwrap().push(disk.root.bytes);
        });
        let disk = scan_with(&root, Arc::new(AtomicBool::new(false)), Some(progress));
        assert!(!disk.cancelled);
        let snapshots = snapshots.lock().unwrap();
        assert!(!snapshots.is_empty());
        assert!(
            snapshots.windows(2).all(|w| w[0] <= w[1]),
            "snapshots {snapshots:?}"
        );
        assert_eq!(*snapshots.last().unwrap(), disk.root.bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn hard_links_count_once() {
        let root = fixture("hardlink");
        write_file(&root.join("a.bin"), 50_000);
        fs::hard_link(root.join("a.bin"), root.join("b.bin")).unwrap();
        let disk = scan(&root);
        assert_eq!(disk.files, 2);
        assert!(disk.root.bytes < 100_000, "bytes {}", disk.root.bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn managed_trees_are_inspect_only_items() {
        // Upstream linux_cleanup_tests fixture shape.
        let root = fixture("managed");
        write_file(&root.join(".cargo/registry/src/pkg/GPUCache/data"), 10_000);
        write_file(&root.join(".cargo/git/db/repo/objects/data"), 10_000);
        write_file(&root.join("app/package.json"), 2);
        write_file(&root.join("app/node_modules/pkg/data"), 10_000);
        let disk = scan(&root);
        let managed: Vec<&Item> = disk.items.iter().filter(|i| i.inspect_only).collect();
        assert_eq!(managed.len(), 2, "items {:?}", disk.items);
        assert!(managed.iter().all(|i| i.kind == Kind::Packages));
        // The GPUCache inside the registry is not a separate item.
        assert_eq!(disk.items.len(), 3, "items {:?}", disk.items);
        assert!(
            disk.items
                .iter()
                .any(|i| i.kind == Kind::Node && !i.inspect_only)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn protected_trees_offer_no_cleanup() {
        let root = fixture("protected");
        write_file(&root.join(".var/app/pkg/GPUCache/data"), 10_000);
        write_file(&root.join(".cargo/bin/tool"), 10_000);
        let disk = scan(&root);
        assert!(disk.items.is_empty(), "items {:?}", disk.items);
        assert_eq!(disk.bloat_bytes, 0);
        assert!(disk.root.bytes >= 20_000);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_inside_managed_root_is_inspect_only() {
        let root = fixture("managed-root");
        write_file(&root.join(".cargo/registry/src/GPUCache/data"), 10_000);
        let disk = scan(&root.join(".cargo/registry"));
        assert_eq!(disk.items.len(), 1, "items {:?}", disk.items);
        assert!(disk.items[0].inspect_only);
        assert_eq!(disk.bloat_bytes, disk.root.bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn linked_worktree_is_a_tree_item() {
        let root = fixture("worktree");
        write_file(&root.join("main/.git/HEAD"), 10);
        write_file(&root.join("main/file.bin"), 10_000);
        fs::create_dir_all(root.join("wt")).unwrap();
        fs::write(
            root.join("wt/.git"),
            "gitdir: /elsewhere/main/.git/worktrees/wt\n",
        )
        .unwrap();
        write_file(&root.join("wt/file.bin"), 20_000);
        // A submodule .git file points into modules/, not worktrees/.
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/.git"), "gitdir: ../main/.git/modules/sub\n").unwrap();
        write_file(&root.join("sub/file.bin"), 5_000);

        let disk = scan(&root);
        assert_eq!(disk.linked_worktrees, 1);
        let trees: Vec<&Item> = disk.items.iter().filter(|i| i.kind == Kind::Tree).collect();
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].name, "wt");
        assert!(trees[0].bytes >= 20_000);
        // Worktree bytes are not bloat.
        assert_eq!(disk.bloat_bytes, 0);
        assert_eq!(disk.sums[Kind::Tree.index()].count, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn configured_cargo_target_renames_cache_item() {
        let root = fixture("configured");
        write_file(&root.join("proj/Cargo.toml"), 10);
        fs::create_dir_all(root.join("proj/.cargo")).unwrap();
        fs::write(
            root.join("proj/.cargo/config.toml"),
            "[build]\ntarget-dir = \"build-out\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("proj/build-out")).unwrap();
        fs::write(root.join("proj/build-out/CACHEDIR.TAG"), CACHE_TAG_HEADER).unwrap();
        write_file(&root.join("proj/build-out/artifact"), 10_000);
        // An unconfigured cache beside it stays a cache.
        fs::create_dir_all(root.join("proj/other-cache")).unwrap();
        fs::write(root.join("proj/other-cache/CACHEDIR.TAG"), CACHE_TAG_HEADER).unwrap();
        write_file(&root.join("proj/other-cache/data"), 10_000);

        let disk = scan(&root);
        assert_eq!(disk.items.len(), 2, "items {:?}", disk.items);
        let configured: Vec<&Item> = disk.items.iter().filter(|i| i.configured).collect();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].kind, Kind::Rust);
        assert_eq!(configured[0].name, "build-out");
        assert_eq!(disk.sums[Kind::Rust.index()].count, 1);
        assert_eq!(disk.sums[Kind::Caches.index()].count, 1);
        let _ = fs::remove_dir_all(&root);
    }
}
