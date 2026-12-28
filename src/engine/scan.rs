//! Parallel directory scan producing a sized tree, ported in spirit from
//! upstream `scan.blood` / `disk.blood`.
//!
//! Semantics kept from upstream:
//! - sizes are allocated blocks (`st_blocks * 512`) on Unix, logical
//!   file lengths on Windows (upstream's `--time` disclaimer there);
//! - mounted entries are skipped and mark their ancestors
//!   incomplete: on Linux a different device than the parent folder,
//!   or a `statx` `STATX_ATTR_MOUNT_ROOT` attribute, which also
//!   catches same-device bind mounts; a mounted directory gets no
//!   child node and a mounted file is not counted (macOS bulk
//!   listings count a mounted/dataless loose file, as upstream);
//! - directory symlinks are not followed, and neither is a symlinked
//!   scan root: it scans as denied and empty, as upstream's no-follow
//!   root open does;
//! - an enumeration or metadata error other than a vanished entry
//!   (`ENOENT`) marks the folder denied and incomplete; the entry is
//!   not counted;
//! - `newest` is the newest file time in the subtree, never seeded
//!   by a directory's own mtime (an empty folder's is 0), and does
//!   not propagate across a bloat or managed boundary, so a project's
//!   `newest` is its own last change; an in-project item's `touched`
//!   is the later of its own and its parent folder's `newest`
//!   (upstream `Disk.finish`);
//! - a folder is `protected` when its role is not Project, it holds
//!   a git marker, a protected name, or (Unix) an entry that is
//!   hidden (other than `.DS_Store`), a symlink or special file, a
//!   hard link or clone, or has no device/inode — upstream
//!   `scan.blood`'s entry rule plus `disk.blood`'s role rule,
//!   propagated to ancestors. Protection withholds the folder
//!   identity (manual cleanup can never move it) except on a bloat
//!   item itself, whose identity is the suggested-cleanup identity
//!   upstream keeps separate; a clone inside withholds even that;
//! - hard-linked files are counted once, and on macOS so are APFS
//!   clones: folders are enumerated with `getattrlistbulk` (upstream
//!   `list_unix`), a file with several links or clones is shared and
//!   only the first copy found counts, a folder containing a clone is
//!   protected (its scan identity is withheld, so neither manual nor
//!   suggested cleanup can move it), and mounted or dataless
//!   (cloud-placeholder) folders are skipped and mark ancestors
//!   incomplete. A bulk listing failure is a denied folder, exactly
//!   as upstream — there is no `read_dir` fallback;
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(not(target_os = "macos"))]
use std::time::UNIX_EPOCH;

#[cfg(windows)]
use super::cargo::{
    ConfigEntry, configured_target_exact, win_cache_tag_exact, win_cargo_alias_marks,
    win_case_flags,
};
use super::classify::{
    Cleanup, KINDS, Kind, MARK_BARE, MARK_CACHE_TAG, MARK_GIT, classify, holds_projects, mark_of,
    protected_folder_name,
};
#[cfg(windows)]
use super::classify::{MARK_CARGO, MARK_WIN_CARGO_TARGET, windows_project_root};
#[cfg(target_os = "linux")]
use super::classify::{linux_cleanup, linux_cleanup_start, linux_extra_roots};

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
    /// Newest file time in this subtree, not crossing a bloat or
    /// managed boundary; 0 when no file counts. Never the folder's
    /// own mtime. Clamped to the u32 seconds upstream stores.
    pub newest: u64,
    pub category: Option<Kind>,
    /// A git checkout exists in this folder or, for a bloat/inside
    /// folder, below it inside the enclosing cache (upstream
    /// propagates checkout markers only inside a cache, so a project
    /// around a cache does not claim the checkout inside it).
    pub contains_checkout: bool,
    /// Manual cleanup must never move this folder (see the module
    /// docs for the entry/role rules). Propagated from descendants.
    pub protected: bool,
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
    /// Iterative: a pathologically deep tree must not overflow the
    /// caller's stack here (see the depth cap in `scan_dir`).
    pub fn bloat_bytes(&self) -> u64 {
        let mut total = 0u64;
        let mut stack: Vec<&Node> = vec![self];
        while let Some(node) = stack.pop() {
            if node.category.is_some() {
                total = total.saturating_add(node.bytes);
            } else {
                stack.extend(node.children.iter());
            }
        }
        total
    }

    pub fn dir_count(&self) -> u64 {
        let mut total = 0u64;
        let mut stack: Vec<&Node> = vec![self];
        while let Some(node) = stack.pop() {
            total = total.saturating_add(1);
            stack.extend(node.children.iter());
        }
        total
    }

    /// Upstream node count: folders plus files of at least 1 MB,
    /// which get their own tile. One iterative pass, O(nodes).
    pub fn node_count(&self) -> u64 {
        let mut total = 0u64;
        let mut stack: Vec<&Node> = vec![self];
        while let Some(node) = stack.pop() {
            total = total.saturating_add(1);
            total = total
                .saturating_add(node.loose.iter().filter(|f| f.bytes >= 1_000_000).count() as u64);
            stack.extend(node.children.iter());
        }
        total
    }
}

impl Drop for Node {
    /// Dismantle deep trees iteratively: the derived drop recurses
    /// once per level and a deep scan (see the depth cap) would
    /// overflow whichever thread drops the disk.
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
            // `node` drops here with no children, so its own Drop
            // returns at once instead of recursing.
        }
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
    /// Newest file time inside this folder itself.
    pub newest: u64,
    /// Age basis (upstream `Item.touched`): for in-project kinds the
    /// later of `newest` and the parent folder's `newest` (the
    /// project's last change outside its bloat), otherwise `newest`.
    pub touched: u64,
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
    seen_links: Mutex<HashSet<(u64, u64)>>,
    cancel: Arc<AtomicBool>,
    progress: Option<ProgressFn>,
    /// Worker permits for the bounded scan pool: spawned workers
    /// plus the calling thread stay within `clamp(cpu, 2, 8)`
    /// concurrent scanners across the whole scan (upstream
    /// `MAX_WORKERS`); a folder that cannot get a permit is
    /// scanned inline by its parent instead of spawning per
    /// subdirectory without bound.
    permits: AtomicUsize,
    /// Configured Linux manager roots (CARGO_HOME, Flatpak dirs…).
    #[cfg(target_os = "linux")]
    extra_roots: Vec<PathBuf>,
}

impl Context {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Take up to `want` worker permits; the count actually taken.
    fn take_permits(&self, want: usize) -> usize {
        let mut taken = 0;
        while taken < want {
            let available = self.permits.load(Ordering::Relaxed);
            if available == 0 {
                break;
            }
            if self
                .permits
                .compare_exchange_weak(
                    available,
                    available - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                taken += 1;
            }
        }
        taken
    }

    fn return_permits(&self, count: usize) {
        self.permits.fetch_add(count, Ordering::Relaxed);
    }
}

/// Upstream worker count: `clamp(cpu_count, 2, MAX_WORKERS)`.
fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn allocated(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}
#[cfg(not(unix))]
fn allocated(meta: &fs::Metadata) -> u64 {
    meta.len()
}

/// Unix seconds as upstream stores them: clamped to u32, so a
/// far-future or pre-epoch time saturates instead of wrapping the
/// age maths that subtracts from `now`.
fn clamp_seconds(seconds: i64) -> u64 {
    seconds.clamp(0, i64::from(u32::MAX)) as u64
}

/// Nanosecond part of a timestamp, validated to a real sub-second
/// value; anything outside is clamped, never trusted raw.
fn clamp_nanos(nanos: i64) -> u32 {
    nanos.clamp(0, 999_999_999) as u32
}

fn entry_id(path: &Path) -> EntryId {
    // Linux identities come from `statx` when it answers, so the
    // root's device encoding matches its children's (see
    // `statx_entry`); elsewhere one symlink metadata read.
    #[cfg(target_os = "linux")]
    if let Ok(Some(info)) = statx_entry(path) {
        return info.identity;
    }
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
            seconds: clamp_seconds(meta.mtime()),
            nanos: clamp_nanos(meta.mtime_nsec()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        EntryId::default()
    }
}

/// Whether an entry sits on a mount relative to its parent folder:
/// a different device than the parent, or a mount-root attribute
/// (same-device bind mount). Pure so the rule is tested without a
/// mount fixture. A zero parent device (unknown) never mounts by
/// device alone.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn entry_mounted(parent_device: u64, device: u64, mount_root: bool) -> bool {
    mount_root || (parent_device != 0 && device != parent_device)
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

/// Whether a Windows entry may contribute marker bits: upstream
/// `list_windows` judges marks only inside the non-skipped branch,
/// so a reparse/offline entry or a volume system folder named like
/// a marker (`Cargo.toml` junction, `$Recycle.Bin`) marks nothing.
/// Unknown attributes count as skipped, as in the scan loop.
#[cfg(any(windows, test))]
fn win_marker_counts(attrs: Option<u32>, name: &str) -> bool {
    attrs.is_some_and(|attrs| !win_skip(attrs)) && !win_skip_name(name)
}

/// `SF_DATALESS`: the contents are in the cloud; listing or opening
/// the entry would download it (upstream `DATALESS`).
const DATALESS: u32 = 0x4000_0000;

/// One macOS folder entry as `getattrlistbulk` returns it, decoded by
/// [`decode_bulk_entry`] from the attribute set upstream requests
/// (`Want` in `scan.blood`): name, device, object type, modification
/// time, flags, inode, mount status, link count, allocated size,
/// clone ID and clone reference count. Decoded on every platform so
/// the pure decoder is tested on Linux CI too; only the enumeration
/// that fills it is macOS-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct BulkEntry {
    name: Vec<u8>,
    /// The kernel reported an error for this entry, or no object type.
    failed: bool,
    regular: bool,
    dir: bool,
    /// Something else is mounted here.
    mounted: bool,
    flags: u32,
    device: u64,
    ino: u64,
    links: u32,
    clone_id: u64,
    clones: u32,
    /// Allocated size (`ATTR_FILE_ALLOCSIZE`).
    bytes: u64,
    modified: u64,
    nanos: u32,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl BulkEntry {
    /// Never offer to move a cache across a mount or containing
    /// offline data (upstream `skip_entry`).
    #[allow(dead_code)] // decoder tests; walk inlines the check
    fn skip(&self) -> bool {
        self.mounted || self.flags & DATALESS != 0
    }

    /// The dedupe key when this file's blocks are shared: several
    /// hard links or several clones mean the space exists once, so
    /// only the first copy found counts (upstream `Link`). Clones key
    /// on `(device, clone_id)`, hard links on `(device, inode)`.
    fn shared_key(&self) -> Option<(u64, u64)> {
        if self.dir || (self.links <= 1 && self.clones <= 1) {
            None
        } else if self.clones > 1 {
            Some((self.device, self.clone_id))
        } else {
            Some((self.device, self.ino))
        }
    }

    /// Upstream's protected-entry rule for a folder's contents: a
    /// non-directory that is not a plain single-link, single-clone
    /// regular file, a hidden name other than `.DS_Store`, or a
    /// missing device/inode makes the containing folder protected
    /// from manual cleanup. `scan_dir` records it on the folder and
    /// withholds the folder identity, except on a bloat item itself
    /// (upstream keeps the suggested-item identity separate from
    /// the manual folder identity this rule guards).
    #[allow(dead_code)] // scan applies the same rule via ListedEntry
    fn protected(&self) -> bool {
        (!self.dir && (!self.regular || self.links != 1 || self.clones > 1))
            || (self.name.first() == Some(&b'.') && self.name != b".DS_Store")
            || self.device == 0
            || self.ino == 0
    }

    /// A clone inside a folder protects the folder: moving it would
    /// free less than its measured size, and the other clone keeps
    /// the blocks alive.
    fn clone_protected(&self) -> bool {
        !self.dir && self.clones > 1
    }
}

/// Decode the `getattrlistbulk` record at `at` in `raw`: its length,
/// the five returned-attribute words, then the attributes in bit
/// order (upstream `entry_at`). Bounds-checked throughout — a record
/// that overruns the buffer or itself is `None`, never a guess.
/// Returns the entry and the offset of the next record.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn decode_bulk_entry(raw: &[u8], at: usize) -> Option<(BulkEntry, usize)> {
    fn u32_at(raw: &[u8], at: usize, end: usize) -> Option<u32> {
        let bytes = raw.get(at..at.checked_add(4)?)?;
        if at + 4 > end {
            return None;
        }
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }
    fn u64_at(raw: &[u8], at: usize, end: usize) -> Option<u64> {
        let bytes = raw.get(at..at.checked_add(8)?)?;
        if at + 8 > end {
            return None;
        }
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }

    // Length plus five attribute words: common, volume, dir, file,
    // and the extended-common ("more") word carrying clone data.
    let len = u32_at(raw, at, raw.len())? as usize;
    let end = at.checked_add(len)?;
    if len < 24 || end > raw.len() {
        return None;
    }
    let common = u32_at(raw, at + 4, end)?;
    let dir = u32_at(raw, at + 12, end)?;
    let file = u32_at(raw, at + 16, end)?;
    let more = u32_at(raw, at + 20, end)?;
    let mut entry = BulkEntry {
        links: 1,
        ..BulkEntry::default()
    };
    let mut q = at + 24;
    if common & 0x2000_0000 != 0 {
        // ATTR_CMN_ERROR
        entry.failed = u32_at(raw, q, end)? != 0;
        q += 4;
    }
    if common & 0x8 == 0 {
        entry.failed = true; // no object type: nothing safe to assume
    }
    if common & 0x1 != 0 {
        // ATTR_CMN_NAME: an attrreference (offset from this field,
        // length counting the trailing NUL).
        let offset = u32_at(raw, q, end)? as i32 as i64;
        let name_len = u32_at(raw, q + 4, end)? as usize;
        let name_at = (q as i64).checked_add(offset)?;
        if name_at < at as i64 {
            return None;
        }
        let name_at = name_at as usize;
        let name_end = name_at.checked_add(name_len)?;
        if name_end > end {
            return None;
        }
        // The length counts the NUL at the end.
        let visible = name_len.saturating_sub(1);
        entry.name = raw.get(name_at..name_at + visible)?.to_vec();
        q += 8;
    }
    if common & 0x2 != 0 {
        // ATTR_CMN_DEVID
        entry.device = u64::from(u32_at(raw, q, end)?);
        q += 4;
    }
    if common & 0x8 != 0 {
        // ATTR_CMN_OBJTYPE: VREG = 1, VDIR = 2.
        let kind = u32_at(raw, q, end)?;
        entry.regular = kind == 1;
        entry.dir = kind == 2;
        q += 4;
    }
    if common & 0x400 != 0 {
        // ATTR_CMN_MODTIME: a 16-byte timespec.
        let seconds = u64_at(raw, q, end)? as i64;
        entry.modified = clamp_seconds(seconds);
        entry.nanos = clamp_nanos(i64::from(u32_at(raw, q + 8, end)?));
        q += 16;
    }
    if common & 0x4_0000 != 0 {
        // ATTR_CMN_FLAGS
        entry.flags = u32_at(raw, q, end)?;
        q += 4;
    }
    if common & 0x200_0000 != 0 {
        // ATTR_CMN_FILEID
        entry.ino = u64_at(raw, q, end)?;
        q += 8;
    }
    if dir & 0x4 != 0 {
        // ATTR_DIR_MOUNTSTATUS
        entry.mounted = u32_at(raw, q, end)? != 0;
        q += 4;
    }
    if file & 0x1 != 0 {
        // ATTR_FILE_LINKCOUNT
        entry.links = u32_at(raw, q, end)?;
        q += 4;
    }
    if file & 0x4 != 0 {
        // ATTR_FILE_ALLOCSIZE
        entry.bytes = (u64_at(raw, q, end)? as i64).max(0) as u64;
        q += 8;
    }
    if more & 0x100 != 0 {
        // ATTR_CMNEXT_CLONEID
        entry.clone_id = u64_at(raw, q, end)?;
        q += 8;
    }
    if more & 0x1000 != 0 {
        // ATTR_CMNEXT_CLONE_REFCNT
        entry.clones = u32_at(raw, q, end)?;
    }
    Some((entry, end))
}

/// Decode `count` bulk records from the front of `raw`. The second
/// answer is false when a record was truncated or malformed; the
/// entries decoded before it are kept, as upstream keeps the entries
/// listed before a failure and marks the folder denied.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn decode_bulk_batch(raw: &[u8], count: usize) -> (Vec<BulkEntry>, bool) {
    // Cap the claimed count by what the buffer could hold (a record
    // is at least its 24-byte header): a corrupt count must not
    // drive a huge allocation or loop. Over-claiming is malformed.
    let cap = raw.len() / 24;
    let complete_claim = count <= cap;
    let count = count.min(cap);
    let mut entries = Vec::with_capacity(count);
    let mut at = 0;
    for _ in 0..count {
        match decode_bulk_entry(raw, at) {
            Some((entry, next)) => {
                entries.push(entry);
                at = next;
            }
            None => return (entries, false),
        }
    }
    (entries, complete_claim)
}

fn modified_secs(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        clamp_seconds(meta.mtime())
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs().min(u64::from(u32::MAX)))
            .unwrap_or(0)
    }
}

/// The fixed 43-byte CACHEDIR.TAG header. Only the header is
/// significant. See <https://bford.info/cachedir/>.
pub const CACHE_TAG_HEADER: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `bytes` starts with the CACHEDIR.TAG signature.
pub fn valid_cache_tag_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= CACHE_TAG_HEADER.len() && &bytes[..CACHE_TAG_HEADER.len()] == CACHE_TAG_HEADER
}

/// Open a marker file without following a symlink and without
/// blocking on a FIFO the name may have become since enumeration
/// (upstream `marker_flags`: `O_NOFOLLOW | O_NONBLOCK` on Unix).
/// The caller rechecks the opened file is regular (and, on macOS,
/// not dataless) before reading.
fn open_marker(path: &Path) -> Option<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()
    }
    #[cfg(not(unix))]
    {
        fs::File::open(path).ok()
    }
}

/// Recheck an opened marker: regular file, the inode enumeration
/// saw (Unix; a missing/zero expected inode never validates, as
/// upstream), and not dataless on macOS, where reading would
/// download it.
fn marker_recheck(file: &fs::File, expected_ino: Option<u64>) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match expected_ino {
            Some(ino) if ino != 0 && meta.ino() == ino => {}
            _ => return false,
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        if meta.st_flags() & DATALESS != 0 {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = expected_ino;
    true
}

/// Whether the CACHEDIR.TAG at `path` is a regular file carrying the
/// signature. A directory, symlink target swap, FIFO or truncated
/// file with that name does not make its folder a cache (upstream
/// `valid_cache_tag`, which also rechecks the opened file is the
/// inode the enumeration saw; `expected_ino` carries that check).
fn valid_cache_tag(path: &Path, expected_ino: Option<u64>) -> bool {
    let Some(mut file) = open_marker(path) else {
        return false;
    };
    if !marker_recheck(&file, expected_ino) {
        return false;
    }
    let mut buf = [0u8; 43];
    file.read_exact(&mut buf).is_ok() && valid_cache_tag_bytes(&buf)
}

/// The gitdir a linked worktree's `.git` file points at, read with
/// the same no-follow/non-blocking marker open and inode/dataless
/// recheck as the cache tag (upstream `linked_tree`): the file must
/// be one `gitdir: <path>` line whose second-to-last component is
/// `worktrees`. A relative gitdir resolves against `folder`.
fn linked_gitdir_marker(folder: &Path, expected_ino: Option<u64>) -> Option<PathBuf> {
    let mut file = open_marker(&folder.join(".git"))?;
    if !marker_recheck(&file, expected_ino) {
        return None;
    }
    let mut bytes = Vec::new();
    file.by_ref().take(4096).read_to_end(&mut bytes).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let line = content.trim();
    if line.contains('\n') {
        return None;
    }
    let target = line.strip_prefix("gitdir: ")?.trim();
    if target.is_empty() {
        return None;
    }
    let normalized = target.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3 || parts[parts.len() - 2] != "worktrees" {
        return None;
    }
    let gitdir = PathBuf::from(target);
    if gitdir.is_absolute() {
        Some(gitdir)
    } else {
        Some(folder.join(gitdir))
    }
}

/// One Linux entry as `statx` reports it: everything the scan needs
/// from a single syscall per entry (upstream `linux_entry`), so no
/// separate metadata/mount/identity stats follow it.
#[cfg(target_os = "linux")]
struct StatxEntry {
    regular: bool,
    dir: bool,
    mount_root: bool,
    bytes: u64,
    links: u32,
    identity: EntryId,
}

/// `statx(AT_SYMLINK_NOFOLLOW | AT_STATX_DONT_SYNC)` on `path`.
/// `Ok(None)` when the kernel or policy refuses `statx` itself
/// (`ENOSYS`/`EPERM`): the caller falls back to plain metadata, as
/// upstream does. Other errors are the entry's own (`ENOENT` for a
/// vanished name, `EACCES`, …) and are returned for the caller to
/// judge.
#[cfg(target_os = "linux")]
fn statx_entry(path: &Path) -> std::io::Result<Option<StatxEntry>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
    const AT_STATX_DONT_SYNC: libc::c_int = 0x4000;
    const STATX_BASIC_STATS: libc::c_uint = 0x0000_07ff;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    // struct statx is 256 bytes: mask u32@0, blksize u32@4,
    // attributes u64@8, nlink u32@16, uid/gid u32@20/24, mode
    // u16@28, ino u64@32, size u64@40, blocks u64@48,
    // attributes_mask u64@56, atime/btime/ctime 16B each @64/80/96,
    // mtime sec i64@112 + nsec u32@120, rdev major/minor u32@128/132,
    // dev major/minor u32@136/140.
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
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOSYS) | Some(libc::EPERM) => Ok(None),
            _ => Err(error),
        };
    }
    let u16_at = |at: usize| u16::from_ne_bytes(buf[at..at + 2].try_into().unwrap_or([0; 2]));
    let u32_at = |at: usize| u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap_or([0; 4]));
    let u64_at = |at: usize| u64::from_ne_bytes(buf[at..at + 8].try_into().unwrap_or([0; 8]));
    let mode = u32::from(u16_at(28));
    let kind = mode & 0xF000;
    // glibc makedev encoding, matching `st_dev` so identities from
    // statx compare equal to metadata identities in revalidation.
    let (major, minor) = (u64::from(u32_at(136)), u64::from(u32_at(140)));
    let device = ((major & 0xfff) << 8)
        | (minor & 0xff)
        | ((minor & !0xff) << 12)
        | ((major & !0xfff) << 32);
    Ok(Some(StatxEntry {
        regular: kind == 0x8000,
        dir: kind == 0x4000,
        mount_root: u64_at(8) & STATX_ATTR_MOUNT_ROOT != 0,
        bytes: u64_at(48).saturating_mul(512),
        links: u32_at(16),
        identity: EntryId {
            device,
            ino: u64_at(32),
            seconds: clamp_seconds(u64_at(112) as i64),
            nanos: clamp_nanos(i64::from(u32_at(120))),
        },
    }))
}

/// One enumerated folder entry, whichever listing produced it: the
/// macOS bulk listing fills every field from the kernel record, the
/// `read_dir` listing fills what entry metadata carries. `bulk`
/// marks the macOS source, whose shared/dataless/protected rules
/// apply; other platforms keep their previous behavior exactly.
struct ListedEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    regular: bool,
    bytes: u64,
    modified: u64,
    identity: Option<EntryId>,
    shared_key: Option<(u64, u64)>,
    mounted: bool,
    dataless: bool,
    clone_protected: bool,
    bulk: bool,
    /// Hard-link count (1 when the listing cannot know, e.g.
    /// Windows) and APFS clone count (bulk listing only).
    links: u32,
    clones: u32,
    /// Windows file attributes, or `None` when they could not be
    /// read; both the skip rules and alias collection judge by them.
    #[cfg(windows)]
    win_attrs: Option<u32>,
}

impl ListedEntry {
    /// Upstream's protected-entry rule (`scan.blood`): this entry
    /// makes its containing folder protected from manual cleanup.
    /// Unix only — upstream applies it on macOS, where folder
    /// identities exist; this port records identities on Linux too,
    /// so the same rule guards manual cleanup there. Windows has
    /// no scan identity to withhold and upstream records none.
    fn protected_entry(&self) -> bool {
        #[cfg(unix)]
        {
            (!self.is_dir && (!self.regular || self.links != 1 || self.clones > 1))
                || (self.name.starts_with('.') && self.name != ".DS_Store")
                || self.identity.is_none_or(|id| id.device == 0 || id.ino == 0)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

/// List `path` with `read_dir` (every platform except macOS).
/// The second answer marks the folder denied: it could not be read,
/// enumeration failed, or an entry's metadata could not be read for
/// a reason other than the entry vanishing (`ENOENT`) between
/// listing and stat — upstream's rule on every platform. A denied
/// entry is dropped and counted nowhere; entries listed before a
/// failure are kept. `parent_device` is the containing folder's
/// device for the per-entry mount check (0 when unknown).
///
/// One stat per entry: `statx` on Linux (size, identity, link count
/// and mount-root attribute together), entry metadata elsewhere.
/// The folder's own identity/modified and each child's come from
/// this listing, so no later stat repeats it.
#[cfg(not(target_os = "macos"))]
fn list_entries(path: &Path, parent_device: u64) -> (Vec<ListedEntry>, bool) {
    let read = match fs::read_dir(path) {
        Ok(read) => read,
        Err(_) => return (Vec::new(), true),
    };
    let mut entries = Vec::new();
    let mut denied = false;
    for entry in read {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                denied = true;
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    denied = true;
                }
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        // Per-entry facts from the one stat. `None` after judging an
        // error: vanished entries skip quietly, others deny.
        #[cfg(target_os = "linux")]
        let statx = match statx_entry(&entry_path) {
            Ok(info) => info,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    denied = true;
                }
                continue;
            }
        };
        #[cfg(target_os = "linux")]
        if let Some(info) = statx {
            let shared_key = (info.regular && info.links > 1)
                .then_some((info.identity.device, info.identity.ino));
            entries.push(ListedEntry {
                name,
                path: entry_path,
                is_dir: info.dir,
                regular: info.regular,
                bytes: if info.dir { 0 } else { info.bytes },
                modified: info.identity.seconds,
                identity: Some(info.identity),
                shared_key,
                mounted: entry_mounted(parent_device, info.identity.device, info.mount_root),
                dataless: false,
                clone_protected: false,
                bulk: false,
                links: info.links,
                clones: 1,
            });
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    denied = true;
                }
                continue;
            }
        };
        #[cfg(windows)]
        let win_attrs = {
            use std::os::windows::fs::MetadataExt;
            Some(meta.file_attributes())
        };
        #[cfg(unix)]
        let (identity, shared_key, links, mounted) = {
            use std::os::unix::fs::MetadataExt;
            let links = meta.nlink().min(u64::from(u32::MAX)) as u32;
            (
                Some(entry_id_of(&meta)),
                (file_type.is_file() && links > 1).then(|| (meta.dev(), meta.ino())),
                links,
                entry_mounted(parent_device, meta.dev(), false),
            )
        };
        #[cfg(not(unix))]
        let (identity, shared_key, links, mounted) = (None, None, 1, false);
        #[cfg(not(unix))]
        let _ = parent_device;
        entries.push(ListedEntry {
            name,
            path: entry_path,
            is_dir: file_type.is_dir(),
            regular: file_type.is_file(),
            bytes: if file_type.is_dir() {
                0
            } else {
                allocated(&meta)
            },
            modified: modified_secs(&meta),
            identity,
            shared_key,
            mounted,
            dataless: false,
            clone_protected: false,
            bulk: false,
            links,
            clones: 1,
            #[cfg(windows)]
            win_attrs,
        });
    }
    (entries, denied)
}

/// The attribute set `getattrlistbulk` must return for every entry,
/// upstream `Want` in `scan.blood`: returned attributes, error, name,
/// device, object type, modification time, flags and inode (common),
/// mount status (dir), link count and allocated size (file), clone
/// ID and clone reference count (extended common, carried in the
/// fork word under `FSOPT_ATTR_CMN_EXTENDED`).
#[cfg(target_os = "macos")]
#[repr(C)]
struct AttrList {
    bitmap_count: u16,
    reserved: u16,
    common: u32,
    volume: u32,
    dir: u32,
    file: u32,
    more: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn getattrlistbulk(
        dir_fd: i32,
        attr_list: *mut AttrList,
        buffer: *mut u8,
        buffer_size: usize,
        options: u64,
    ) -> i32;
}

/// List `path` with `getattrlistbulk` (macOS, upstream `list_unix`).
/// The second answer marks the folder denied: the folder could not
/// be opened, a bulk call failed, a record was malformed, or an entry
/// reported an error — entries listed before the failure are kept,
/// as upstream keeps them. There is no `read_dir` fallback.
#[cfg(target_os = "macos")]
fn list_entries(path: &Path, _parent_device: u64) -> (Vec<ListedEntry>, bool) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return (Vec::new(), true);
    };
    // SAFETY: c_path is NUL-terminated; the flags open the folder
    // itself without following a final symlink, as upstream's
    // no-follow DirFd open does.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return (Vec::new(), true);
    }
    let mut entries = Vec::new();
    let mut denied = false;
    // Reuse one bulk buffer per worker thread (upstream keeps one
    // per worker for the whole scan) instead of allocating 256 KiB
    // per folder. Listing never re-enters on the same thread: a
    // folder's entries are fully listed before any child is scanned.
    thread_local! {
        static BULK_BUFFER: std::cell::RefCell<Vec<u8>> =
            std::cell::RefCell::new(Vec::new());
    }
    let mut buffer = BULK_BUFFER.with(|held| std::mem::take(&mut *held.borrow_mut()));
    if buffer.len() < 256 * 1024 {
        buffer.resize(256 * 1024, 0);
    }
    loop {
        let mut want = AttrList {
            bitmap_count: 5,
            reserved: 0,
            common: 0xA204_040B,
            volume: 0,
            dir: 0x4,
            file: 0x5,
            more: 0x1100,
        };
        // SAFETY: fd is the open folder, want is the documented
        // attrlist, buffer is writable for its length, and 0x21 is
        // FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED (upstream OPTIONS).
        let count =
            unsafe { getattrlistbulk(fd, &mut want, buffer.as_mut_ptr(), buffer.len(), 0x21) };
        if count < 0 {
            denied = true;
            break;
        }
        if count == 0 {
            break;
        }
        let (batch, complete) = decode_bulk_batch(&buffer, count as usize);
        if !complete {
            denied = true;
        }
        for entry in batch {
            if entry.failed || entry.name.is_empty() {
                denied = true;
                continue;
            }
            let name = String::from_utf8_lossy(&entry.name).into_owned();
            entries.push(ListedEntry {
                // The path keeps the exact name bytes; only the
                // display name is lossy, as with `read_dir`.
                path: path.join(std::ffi::OsStr::from_bytes(&entry.name)),
                name,
                is_dir: entry.dir,
                regular: entry.regular,
                bytes: entry.bytes,
                modified: entry.modified,
                identity: Some(EntryId {
                    device: entry.device,
                    ino: entry.ino,
                    seconds: entry.modified,
                    nanos: entry.nanos,
                }),
                shared_key: entry.shared_key(),
                mounted: entry.mounted,
                dataless: entry.flags & DATALESS != 0,
                clone_protected: entry.clone_protected(),
                bulk: true,
                links: entry.links,
                clones: entry.clones,
            });
        }
        if !complete {
            break;
        }
    }
    // SAFETY: fd came from the open above and is closed once.
    unsafe {
        libc::close(fd);
    }
    BULK_BUFFER.with(|held| *held.borrow_mut() = buffer);
    (entries, denied)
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
///
/// The walk runs on a thread with a large stack: `scan_dir` recurses
/// to the depth cap (1024, beyond which folders land incomplete —
/// upstream's queue has no cap, this port's recursion does; tree
/// walks and drop are iterative so only the scan itself recurses).
/// If that thread cannot spawn, the scan runs inline.
pub fn scan_with(root: &Path, cancel: Arc<AtomicBool>, progress: Option<ProgressFn>) -> Disk {
    let root_owned = root.to_path_buf();
    let thread_cancel = cancel.clone();
    let thread_progress = progress.clone();
    let spawned = std::thread::Builder::new()
        .name("leech-scan".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || scan_inner(&root_owned, thread_cancel, thread_progress));
    match spawned {
        Ok(handle) => match handle.join() {
            Ok(disk) => disk,
            Err(panic) => std::panic::resume_unwind(panic),
        },
        Err(_) => scan_inner(root, cancel, progress),
    }
}

/// Linux canonical root without following a final symlink (upstream
/// `canonical_linux_path(root, false)`): open the folder itself
/// no-follow and read its path back from `/proc/self/fd`. Parent
/// symlinks and `..` resolve; a symlinked root fails to open.
#[cfg(target_os = "linux")]
fn canonical_linux_root(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)
        .ok()?;
    let resolved = fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).ok()?;
    let text = resolved.to_str()?;
    if !text.starts_with('/') || text.ends_with(" (deleted)") {
        return None;
    }
    Some(resolved)
}

fn scan_inner(root: &Path, cancel: Arc<AtomicBool>, progress: Option<ProgressFn>) -> Disk {
    // Linux: resolve the root through any parent symlink so managed
    // data is recognized even through aliases (upstream Scan.run),
    // without following a final symlink. When resolution fails the
    // scan still shows sizes, but offers no Trash: the root is
    // treated as protected.
    #[cfg(target_os = "linux")]
    let (root_owned, root_cleanup, extra_roots) = {
        let extra = linux_extra_roots();
        match canonical_linux_root(root) {
            Some(resolved) => {
                let mut cleanup = linux_cleanup_start(&resolved, &extra);
                if cleanup == Cleanup::Normal {
                    cleanup = linux_cleanup_start(root, &extra);
                }
                (resolved, cleanup, extra)
            }
            None => {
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
    let root_str = root.to_string_lossy();
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root_str.clone().into_owned());
    // A symlinked, non-directory or missing root is never followed
    // or enumerated: denied and empty, as upstream's no-follow root
    // open leaves it.
    let root_meta = fs::symlink_metadata(root).ok();
    if root_meta
        .as_ref()
        .is_none_or(|meta| meta.file_type().is_symlink() || !meta.is_dir())
    {
        let mut node = empty_node(root, &name);
        node.denied = true;
        node.incomplete = true;
        node.protected = true;
        node.modified = root_meta.as_ref().map(modified_secs).unwrap_or(0);
        return build_disk(node, cancel.load(Ordering::Relaxed));
    }
    let ctx = Context {
        seen_links: Mutex::new(HashSet::new()),
        cancel,
        progress,
        permits: AtomicUsize::new(worker_count().saturating_sub(1).max(1)),
        #[cfg(target_os = "linux")]
        extra_roots,
    };
    // Upstream judges the root by every component on Windows
    // (`windows_project_root`); elsewhere a hidden or Library
    // component anywhere in the path makes it a system root.
    #[cfg(windows)]
    let root_project = windows_project_root(root);
    #[cfg(not(windows))]
    let root_project = !root_str.contains("/.") && !root_str.contains("/Library");
    let root_identity = entry_id(root);
    let root_modified = root_meta.as_ref().map(modified_secs).unwrap_or(0);
    #[cfg(windows)]
    let root_win_attrs = {
        use std::os::windows::fs::MetadataExt;
        root_meta.as_ref().map(|meta| meta.file_attributes())
    };
    #[cfg(not(windows))]
    let root_win_attrs: Option<u32> = None;
    let (tree, _clone_protected) = scan_dir(
        root,
        &name,
        "",
        "",
        0,
        root_project,
        false,
        true,
        0,
        Some(root_identity),
        root_modified,
        root_win_attrs,
        root_cleanup,
        &ctx,
    );
    let mut disk = build_disk(tree, ctx.cancelled());
    apply_configured_targets(&mut disk);
    disk
}

/// Rename cache items that are a project's configured Cargo target
/// (`build.target-dir`) to Rust builds. Windows-only, as upstream:
/// on Unix no cache item is ever renamed. Only items that survived
/// the scan with an exact, handle-validated CACHEDIR.TAG are
/// renamed, the config is read from the scan's own inventory of the
/// project's exact `.cargo` folder, and the declared path is never
/// opened (upstream `Disk.finish` + `cargo_target.blood`).
#[cfg(not(windows))]
fn apply_configured_targets(_disk: &mut Disk) {}

#[cfg(windows)]
fn apply_configured_targets(disk: &mut Disk) {
    // A project and the inventory of its exact `.cargo` folder:
    // (project, .cargo folder, legacy entry, modern entry).
    type Project = (PathBuf, PathBuf, ConfigEntry, ConfigEntry);
    fn config_entry(cargo: &Node, name: &str) -> ConfigEntry {
        if let Some(file) = cargo.loose.iter().find(|file| file.name == name) {
            // Loose bytes are logical lengths on Windows, the size
            // upstream's enumeration judged.
            ConfigEntry::File(file.bytes)
        } else if cargo.children.iter().any(|child| child.name == name) {
            ConfigEntry::Other
        } else {
            ConfigEntry::Absent
        }
    }
    fn collect(node: &Node, projects: &mut Vec<Project>, tags: &mut HashSet<PathBuf>) {
        // Upstream records a cache tag for promotion only on a
        // bloat folder with no checkout or bare markers under a
        // Windows project root; the exact handle validation runs
        // again below before any rename.
        if node.cache_tag
            && node.category == Some(Kind::Caches)
            && node.marks & MARK_GIT == 0
            && node.marks & MARK_BARE != MARK_BARE
            && windows_project_root(&node.path)
        {
            tags.insert(node.path.clone());
        }
        if node.is_project
            && node.marks & MARK_CARGO != 0
            && node.marks & MARK_BARE != MARK_BARE
            && !node.incomplete
            && !node.managed_data
            && let Some(cargo) = node
                .children
                .iter()
                .find(|child| child.name == ".cargo" && !child.denied && !child.incomplete)
        {
            projects.push((
                node.path.clone(),
                cargo.path.clone(),
                config_entry(cargo, "config"),
                config_entry(cargo, "config.toml"),
            ));
        }
    }
    let mut projects = Vec::new();
    let mut tags = HashSet::new();
    let mut stack: Vec<&Node> = vec![&disk.root];
    while let Some(node) = stack.pop() {
        collect(node, &mut projects, &mut tags);
        stack.extend(node.children.iter());
    }
    if projects.is_empty() {
        return;
    }
    let targets: HashSet<PathBuf> = projects
        .iter()
        .filter_map(|(project, cargo, legacy, modern)| {
            configured_target_exact(project, cargo, *legacy, *modern)
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    for item in &mut disk.items {
        if item.kind == Kind::Caches
            && tags.contains(&item.path)
            && targets.contains(&item.path)
            && win_cache_tag_exact(&item.path)
        {
            item.kind = Kind::Rust;
            item.configured = true;
            // Zero-byte items are excluded from sums, so only a
            // counted item moves its sum across.
            if item.bytes > 0 {
                let caches = &mut disk.sums[Kind::Caches.index()];
                caches.bytes = caches.bytes.saturating_sub(item.bytes);
                caches.count = caches.count.saturating_sub(1);
                let rust = &mut disk.sums[Kind::Rust.index()];
                rust.bytes = rust.bytes.saturating_add(item.bytes);
                rust.count = rust.count.saturating_add(1);
            }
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
    collect_items(&disk.root, &mut disk.items);
    crate::engine::filter::apply_touched(&mut disk.items, &disk.root);
    // Largest first; equal sizes order by path so the list is
    // deterministic across scans (upstream sorts by bytes only).
    disk.items
        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    disk.linked_worktrees = disk
        .items
        .iter()
        .filter(|item| item.kind == Kind::Tree)
        .count() as u64;
    disk.bloat_bytes = summarize_items(&disk.items, &mut disk.sums);
    disk
}

/// Per-kind sums and the bloat total for `items`. Zero-byte items
/// are listed but excluded from every sum (upstream `Disk.measure`
/// skips them); worktree items sum under `Kind::Tree` but are not
/// bloat. The bloat total counts topmost non-worktree items once:
/// a managed tree inside the Trash is listed, but its bytes already
/// sit in the Trash item. Counted ancestors are found with a
/// path-sorted stack, O(n log n), not a scan of every counted path
/// per item.
pub(crate) fn summarize_items(items: &[Item], sums: &mut [Sum; 15]) -> u64 {
    *sums = [Sum::default(); 15];
    for item in items {
        if item.bytes == 0 {
            continue;
        }
        let sum = &mut sums[item.kind.index()];
        sum.bytes = sum.bytes.saturating_add(item.bytes);
        sum.count = sum.count.saturating_add(1);
    }
    let mut paths: Vec<(&Path, u64)> = items
        .iter()
        .filter(|item| item.bytes > 0 && item.kind != Kind::Tree)
        .map(|item| (item.path.as_path(), item.bytes))
        .collect();
    paths.sort_unstable();
    let mut bloat_bytes = 0u64;
    let mut counted: Vec<&Path> = Vec::new();
    for (path, bytes) in paths {
        while counted
            .last()
            .is_some_and(|ancestor| !path.starts_with(ancestor))
        {
            counted.pop();
        }
        if counted.is_empty() {
            // Not inside an already counted item: count it once;
            // nested items below it are already in its bytes.
            bloat_bytes = bloat_bytes.saturating_add(bytes);
            counted.push(path);
        }
    }
    bloat_bytes
}

fn count_denied(node: &Node) -> u64 {
    let mut total = 0u64;
    let mut stack: Vec<&Node> = vec![node];
    while let Some(node) = stack.pop() {
        total = total.saturating_add(u64::from(node.denied));
        stack.extend(node.children.iter());
    }
    total
}

fn item_of(node: &Node, kind: Kind, parent_newest: u64) -> Item {
    Item {
        path: node.path.clone(),
        name: node.name.clone(),
        kind,
        bytes: node.bytes,
        newest: node.newest,
        touched: if kind.in_project() {
            node.newest.max(parent_newest)
        } else {
            node.newest
        },
        inspect_only: node.inspect_only,
        configured: node.configured,
        incomplete: node.incomplete,
        contains_managed: node.contains_managed,
        identity: node.identity,
    }
}

/// Gather cleanup candidates, iteratively. A bloat item's
/// descendants are inside it and never separate bloat items, but a
/// linked worktree or managed tree inside any cache — suppressed,
/// suggested, or inside the Trash — stays visible as its own
/// review item (upstream keeps `trees` and inspect-only items
/// regardless of the enclosing cache). Zero-byte worktrees are
/// kept; sums exclude them (see [`summarize_items`]).
fn collect_items(root: &Node, out: &mut Vec<Item>) {
    // (node, parent newest, inside trash, inside a suggested item)
    let mut stack: Vec<(&Node, u64, bool, bool)> = vec![(root, 0, false, false)];
    while let Some((node, parent_newest, inside_trash, inside_item)) = stack.pop() {
        if node.inspect_only {
            // Managed tree root: measured once, never offered for
            // cleanup, and its contents are not separate items.
            out.push(item_of(node, Kind::Packages, parent_newest));
            continue;
        }
        let mut child_inside_trash = inside_trash;
        let mut child_inside_item = inside_item;
        if let Some(kind) = node.category {
            // Protect checkouts, worktrees and managed installs
            // inside generic caches; the enclosing cache is not
            // suggested, but review items inside it stay visible.
            let suppressed = kind.drains()
                && (node.contains_checkout || node.contains_managed || node.incomplete);
            if !suppressed && !inside_trash && !inside_item {
                out.push(item_of(node, kind, parent_newest));
            }
            if kind == Kind::Trash {
                // Leech never moves the Trash itself, so its
                // contents must not hide a managed tree or worktree
                // inside it; bloat inside it is not suggested.
                child_inside_trash = true;
            } else if !suppressed {
                child_inside_item = true;
            }
        } else if node.linked {
            out.push(item_of(node, Kind::Tree, parent_newest));
        }
        // Reverse so items collect in tree order before the size sort.
        for child in node.children.iter().rev() {
            stack.push((child, node.newest, child_inside_trash, child_inside_item));
        }
    }
}

/// A zeroed node for a folder that could not be scanned at all
/// (scan worker panic containment, denied root).
fn empty_node(path: &Path, name: &str) -> Node {
    Node {
        name: name.to_string(),
        path: path.to_path_buf(),
        bytes: 0,
        files: 0,
        denied: false,
        incomplete: false,
        modified: 0,
        newest: 0,
        category: None,
        contains_checkout: false,
        protected: true,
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
        children: Vec::new(),
        loose: Vec::new(),
    }
}

/// Scan one folder. The second answer is clone protection: this
/// folder or a descendant holds an APFS clone, so the folder's scan
/// identity is withheld even on a bloat item and no cleanup path
/// can move it. Ordinary protection rides on `Node::protected`.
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
    identity: Option<EntryId>,
    modified: u64,
    win_attrs: Option<u32>,
    cleanup: Cleanup,
    ctx: &Context,
) -> (Node, bool) {
    let parent_device = identity.map(|id| id.device).unwrap_or(0);
    let mut node = Node {
        name: name.to_string(),
        path: path.to_path_buf(),
        bytes: 0,
        files: 0,
        denied: false,
        incomplete: false,
        modified,
        // Never seeded by the folder's own mtime: an empty folder's
        // newest is 0 (upstream `Listed.newest` starts at 0).
        newest: 0,
        category: None,
        contains_checkout: false,
        protected: true,
        identity: identity.unwrap_or_default(),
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
    if ctx.cancelled() || depth > 1024 {
        // Depth cap: pathologically deep trees must not overflow
        // the scan thread stack (uncatchable abort). The scan runs
        // on a 32 MiB stack (see `scan_with`); beyond the cap the
        // folder lands incomplete and protected, never guessed.
        node.incomplete = true;
        return (node, false);
    }
    // A reparse/offline folder itself is never enumerated (upstream
    // `list_windows` checks the folder before listing it): denied,
    // so the parent — or the `--time` private count — says so.
    // Attributes come from the parent listing (or the root check),
    // so no extra stat per folder.
    #[cfg(windows)]
    if win_attrs.is_some_and(win_skip) {
        node.denied = true;
        node.incomplete = true;
        return (node, false);
    }
    #[cfg(not(windows))]
    let _ = win_attrs;

    // Entries listed before a failure are kept; the folder is
    // denied and incomplete (see `list_entries`).
    let (entries, listing_denied) = list_entries(path, parent_device);
    if listing_denied {
        node.denied = true;
        node.incomplete = true;
    }
    // Protected-entry rule over every listed entry, skipped ones
    // included, as upstream judges it before the skip check.
    let own_entry_protected = entries.iter().any(|entry| entry.protected_entry());

    // Marker files in this folder decide what it and its children are.
    // Inside managed data the generic rules never apply (upstream
    // suppresses marks there), so a GPUCache in the Nix store is not
    // a separate cache item.
    let mut own_marks: u16 = 0;
    #[cfg(windows)]
    let mut aliases: u16 = 0;
    if cleanup == Cleanup::Normal {
        for entry in &entries {
            // Windows marks are judged only on non-skipped entries
            // (upstream `list_windows`): a reparse/offline entry or
            // volume system folder marks nothing, aliases included.
            #[cfg(windows)]
            if !win_marker_counts(entry.win_attrs, &entry.name) {
                continue;
            }
            let mark = mark_of(&entry.name, entry.regular);
            #[cfg(windows)]
            {
                if entry.is_dir
                    && entry.name != "target"
                    && entry.name.eq_ignore_ascii_case("target")
                {
                    aliases |= MARK_WIN_CARGO_TARGET;
                }
                if !entry.is_dir
                    && mark != MARK_CARGO
                    && entry.name.eq_ignore_ascii_case("cargo.toml")
                {
                    aliases |= MARK_CARGO;
                }
            }
            // A CACHEDIR.TAG only validates with its signature
            // verified and, on macOS, never when dataless: opening
            // it would download it. Off Windows an invalid tag
            // contributes no mark; on Windows upstream retains the
            // mark (the folder classifies as a cache) and only the
            // exact validated tag promotes a configured target.
            if mark == MARK_CACHE_TAG {
                if entry.regular
                    && !entry.dataless
                    && valid_cache_tag(&entry.path, entry.identity.map(|id| id.ino))
                {
                    node.cache_tag = true;
                } else if cfg!(not(windows)) {
                    continue;
                }
            }
            if mark == MARK_GIT
                && entry.regular
                && !entry.dataless
                && let Some(gitdir) = linked_gitdir_marker(path, entry.identity.map(|id| id.ino))
            {
                node.linked = true;
                node.gitdir = Some(gitdir);
            }
            own_marks |= mark;
        }
    }
    #[cfg(windows)]
    if aliases != 0 && !node.denied && !ctx.cancelled() {
        own_marks |=
            win_cargo_alias_marks(aliases, own_marks & MARK_CARGO != 0, win_case_flags(path));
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
    // Upstream `Node.protected`: entry rule, non-project role, git
    // marker, or a protected folder name under a project parent.
    // Descendants propagate into it below.
    node.protected = own_entry_protected
        || role != Role::Project
        || own_marks & MARK_GIT != 0
        || (!is_root && parent_project && protected_folder_name(name));

    let mut subdirs: Vec<ListedEntry> = Vec::new();
    let mut own_clone_protected = false;
    for entry in entries {
        // Windows: reparse/offline/recall entries and the volume
        // system folders are omitted entirely — not counted, not
        // recursed into — and the parent is marked incomplete so
        // its total never claims to be the whole folder. Attributes
        // come from the entry's own metadata (no link followed).
        #[cfg(windows)]
        if !win_marker_counts(entry.win_attrs, &entry.name) {
            node.incomplete = true;
            continue;
        }
        if entry.is_dir {
            if entry.mounted || entry.dataless {
                // Mounted or dataless folder: never enumerated, no
                // child node, ancestors incomplete (upstream
                // `skip_entry` on a directory; Linux mount check
                // against the parent device, bind mounts included).
                node.incomplete = true;
                continue;
            }
            subdirs.push(entry);
            continue;
        }
        if entry.mounted && !entry.bulk {
            // Linux mounted file (bind mount, other device): skipped
            // and not counted, as upstream `list_linux` skips it.
            // A macOS bulk-listed mounted/dataless loose file counts
            // and marks the folder incomplete, as upstream does.
            node.incomplete = true;
            continue;
        }
        if entry.bulk && (entry.mounted || entry.dataless) {
            node.incomplete = true;
        }
        if entry.clone_protected {
            own_clone_protected = true;
        }
        let mut bytes = entry.bytes;
        node.files = node.files.saturating_add(1);
        if bytes > 0
            && let Some(key) = entry.shared_key
        {
            // Hard link or clone already counted: the space exists
            // once, so only the first copy found counts.
            let mut seen = ctx.seen_links.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.insert(key) {
                bytes = 0;
            }
        }
        node.newest = node.newest.max(entry.modified);
        node.bytes = node.bytes.saturating_add(bytes);
        // A loose file keeps its identity only when upstream
        // records one (`file_ids`): a plain regular file with one
        // link, one clone, no mount or dataless flag, and a real
        // device/inode. A clone, hard link, symlink or special file
        // can therefore never be picked for manual cleanup.
        let identity = if !entry.regular
            || entry.links != 1
            || entry.clones > 1
            || entry.mounted
            || entry.dataless
            || entry
                .identity
                .is_none_or(|id| id.device == 0 || id.ino == 0)
        {
            EntryId::default()
        } else {
            entry.identity.unwrap_or_default()
        };
        // Move the listed name/path into the file node: no second
        // PathBuf clone per loose file. (Aggregating small loose
        // files upstream-style, with nodes only from 1 MB, is
        // deferred: the treemap and manual cleanup read `loose`.)
        node.loose.push(FileNode {
            name: entry.name,
            path: entry.path,
            bytes,
            modified: entry.modified,
            identity,
        });
    }

    // Recurse into subdirectories. The mount decision was made per
    // entry in the listing; identity and modified come from it too,
    // so no stat repeats here.
    let scan_child = |entry: &ListedEntry| -> (Node, bool) {
        let child_cleanup = if cleanup != Cleanup::Normal {
            Cleanup::Protected // nested inside managed/protected data
        } else {
            #[cfg(target_os = "linux")]
            {
                linux_cleanup(&entry.path, &ctx.extra_roots)
            }
            #[cfg(not(target_os = "linux"))]
            {
                Cleanup::Normal
            }
        };
        scan_dir(
            &entry.path,
            &entry.name,
            name,
            parent,
            own_marks,
            child_project,
            child_inside,
            false,
            depth + 1,
            entry.identity,
            entry.modified,
            {
                #[cfg(windows)]
                {
                    entry.win_attrs
                }
                #[cfg(not(windows))]
                {
                    None
                }
            },
            child_cleanup,
            ctx,
        )
    };

    let mut child_clone_protected = false;
    if depth == 0 && ctx.progress.is_some() {
        // Live drawing: scan top-level folders one by one (each still
        // fans out internally) and publish a partial snapshot as they
        // land, so the map grows instead of appearing all at once.
        let progress = ctx.progress.clone().expect("checked above");
        let mut last_emit = Instant::now() - Duration::from_millis(200);
        emit_snapshot(&node, own_marks, ctx.cancelled(), &progress);
        for (index, entry) in subdirs.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            let (child, protected) = scan_child(entry);
            child_clone_protected |= protected;
            node.children.push(child);
            let last = index + 1 == subdirs.len();
            if last || last_emit.elapsed() >= Duration::from_millis(100) {
                emit_snapshot(&node, own_marks, ctx.cancelled(), &progress);
                last_emit = Instant::now();
            }
        }
    } else if subdirs.len() > 1 && (depth < 3 || subdirs.len() >= 4) {
        for (child, protected) in scan_children_pool(&subdirs, ctx, &scan_child) {
            child_clone_protected |= protected;
            node.children.push(child);
        }
    } else {
        for entry in &subdirs {
            let (child, protected) = scan_child(entry);
            child_clone_protected |= protected;
            node.children.push(child);
        }
    }

    // Checkout markers propagate only inside the enclosing cache
    // (upstream `Disk.finish`): a bloat/inside folder claims a
    // checkout below it, the project around the cache does not.
    node.contains_checkout = own_marks & MARK_GIT != 0
        || (matches!(role, Role::Bloat | Role::Inside)
            && node.children.iter().any(|c| c.contains_checkout));
    node.contains_managed = node.managed_data || node.children.iter().any(|c| c.contains_managed);
    for child in &node.children {
        node.bytes = node.bytes.saturating_add(child.bytes);
        node.files = node.files.saturating_add(child.files);
        // Newest does not cross a bloat or managed boundary: bloat
        // writes do not make the project look touched, and managed
        // data does not touch the folder around it. Inside a bloat
        // or managed tree it propagates normally.
        let child_bloat = child.category.is_some() && !child.inspect_only;
        let managed_crossing = child.managed_data && !node.managed_data;
        if !child_bloat && !managed_crossing {
            node.newest = node.newest.max(child.newest);
        }
        if child.incomplete {
            node.incomplete = true;
        }
        if child.protected {
            node.protected = true;
        }
    }
    // Largest first, ties by name then path: deterministic order.
    node.children.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    node.loose.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    // Protection withholds the folder identity (upstream
    // `folder_ids`): the folder stays listed with its measured
    // size, but manual selection refuses it and revalidation
    // cannot match it, so it never moves. A bloat item keeps its
    // identity — that is the suggested-cleanup identity upstream
    // stores separately — unless a clone inside protects it, which
    // withholds every identity on the path up.
    let clone_protected = own_clone_protected || child_clone_protected;
    if clone_protected || (node.protected && (node.category.is_none() || node.inspect_only)) {
        node.identity = EntryId::default();
    }
    (node, clone_protected)
}

/// Scan subdirectories on the bounded worker pool: spawned workers
/// (permits from `ctx`, at most `clamp(cpu, 2, 8)` across the whole
/// scan) plus the calling thread pull folder indexes from a shared
/// queue, so no thread is spawned per subdirectory and a spawn
/// failure just leaves more work for the queue's remaining workers.
/// A panicking subtree lands as a denied/incomplete folder.
fn scan_children_pool<F>(
    subdirs: &[ListedEntry],
    ctx: &Context,
    scan_child: &F,
) -> Vec<(Node, bool)>
where
    F: Fn(&ListedEntry) -> (Node, bool) + Sync,
{
    let results: Mutex<Vec<Option<(Node, bool)>>> =
        Mutex::new((0..subdirs.len()).map(|_| None).collect());
    let next = AtomicUsize::new(0);
    let work = || loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(entry) = subdirs.get(index) else {
            break;
        };
        let scanned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_child(entry)))
            .unwrap_or_else(|_| {
                let mut node = empty_node(&entry.path, &entry.name);
                node.denied = true;
                node.incomplete = true;
                (node, false)
            });
        if let Some(slot) = results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(index)
        {
            *slot = Some(scanned);
        }
    };
    let permits = ctx.take_permits(subdirs.len().saturating_sub(1).min(worker_count()));
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..permits {
            match std::thread::Builder::new()
                .name("leech-scan-worker".to_string())
                .stack_size(32 * 1024 * 1024)
                .spawn_scoped(scope, &work)
            {
                Ok(handle) => handles.push(handle),
                // Spawn failure is graceful: the calling thread and
                // any workers that did spawn drain the queue.
                Err(_) => break,
            }
        }
        work();
        for handle in handles {
            let _ = handle.join();
        }
    });
    ctx.return_permits(permits);
    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .zip(subdirs.iter())
        .map(|(slot, entry)| {
            slot.unwrap_or_else(|| {
                let mut node = empty_node(&entry.path, &entry.name);
                node.denied = true;
                node.incomplete = true;
                (node, false)
            })
        })
        .collect()
}

/// Publish a partial [`Disk`] from the root node scanned so far.
/// Totals are recomputed from the loose files plus finished children,
/// so they only grow towards the final scan. The snapshot owns its
/// tree (`ProgressFn` takes a `Disk`), so finished children are
/// cloned — throttled by the caller; sharing them would need an
/// `Arc` tree API. Incompleteness already on the root (denied
/// listing, skipped entries, cancellation) is preserved, never
/// recomputed away.
fn emit_snapshot(root: &Node, own_marks: u16, cancelled: bool, progress: &ProgressFn) {
    let mut partial = root.clone();
    partial.bytes = partial
        .loose
        .iter()
        .map(|f| f.bytes)
        .chain(partial.children.iter().map(|c| c.bytes))
        .fold(0u64, u64::saturating_add);
    partial.files = partial
        .children
        .iter()
        .map(|c| c.files)
        .fold(partial.loose.len() as u64, u64::saturating_add);
    partial.newest = partial
        .loose
        .iter()
        .map(|f| f.modified)
        .chain(partial.children.iter().filter_map(|child| {
            let child_bloat = child.category.is_some() && !child.inspect_only;
            let managed_crossing = child.managed_data && !partial.managed_data;
            (!child_bloat && !managed_crossing).then_some(child.newest)
        }))
        .max()
        .unwrap_or(0);
    partial.incomplete = root.incomplete || partial.children.iter().any(|c| c.incomplete);
    partial.protected = root.protected || partial.children.iter().any(|c| c.protected);
    partial.contains_checkout = own_marks & MARK_GIT != 0
        || (partial.category.is_some()
            && !partial.inspect_only
            && partial.children.iter().any(|c| c.contains_checkout));
    partial.contains_managed =
        partial.managed_data || partial.children.iter().any(|c| c.contains_managed);
    partial.children.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    progress(build_disk(partial, cancelled));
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
        // Off Windows only the valid tag classifies. On Windows
        // upstream retains the CACHEDIR.TAG mark even when the
        // signature is invalid (or the name is a directory), so all
        // three folders classify as caches; only the valid tag is
        // recorded for configured-target promotion.
        #[cfg(not(windows))]
        {
            assert_eq!(disk.items.len(), 1, "items {:?}", disk.items);
            assert_eq!(disk.items[0].kind, Kind::Caches);
            assert_eq!(disk.items[0].name, "valid");
        }
        #[cfg(windows)]
        {
            assert_eq!(disk.items.len(), 3, "items {:?}", disk.items);
            assert!(disk.items.iter().all(|i| i.kind == Kind::Caches));
            let valid = disk
                .root
                .children
                .iter()
                .find(|child| child.name == "valid")
                .expect("valid folder scanned");
            assert!(valid.cache_tag);
            assert!(
                disk.root
                    .children
                    .iter()
                    .filter(|child| child.name != "valid")
                    .all(|child| !child.cache_tag)
            );
        }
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
        // Worktree bytes are not bloat, but they sum under their
        // own kind.
        assert_eq!(disk.bloat_bytes, 0);
        assert_eq!(disk.sums[Kind::Tree.index()].count, 1);
        assert!(disk.sums[Kind::Tree.index()].bytes >= 20_000);
        let _ = fs::remove_dir_all(&root);
    }

    fn configured_fixture(tag: &str) -> PathBuf {
        let root = fixture(tag);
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
        root
    }

    #[cfg(windows)]
    #[test]
    fn configured_cargo_target_renames_cache_item() {
        let root = configured_fixture("configured");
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

    #[cfg(not(windows))]
    #[test]
    fn configured_cargo_target_never_renames_off_windows() {
        // Upstream configured targets are Windows-only: the same
        // fixture keeps both folders as plain app caches on Unix.
        let root = configured_fixture("configured-unix");
        let disk = scan(&root);
        assert_eq!(disk.items.len(), 2, "items {:?}", disk.items);
        assert!(disk.items.iter().all(|i| !i.configured));
        assert!(disk.items.iter().all(|i| i.kind == Kind::Caches));
        assert_eq!(disk.sums[Kind::Rust.index()].count, 0);
        assert_eq!(disk.sums[Kind::Caches.index()].count, 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_cargo_aliases_classify_in_insensitive_directory() {
        // `TARGET` beside a `cargo.toml` alias file: both alias marks
        // promote only because the project directory is proven
        // case-insensitive, which the default NTFS fixture is.
        let root = fixture("alias");
        write_file(&root.join("proj/cargo.toml"), 10);
        write_file(&root.join("proj/TARGET/artifact"), 10_000);
        // An alias folder with no Cargo file at all stays ordinary.
        write_file(&root.join("plain/TARGET/artifact"), 10_000);
        assert_eq!(
            win_case_flags(&root.join("proj")),
            Some(0),
            "fixture directory must be case-insensitive for this test"
        );
        let disk = scan(&root);
        assert_eq!(disk.items.len(), 1, "items {:?}", disk.items);
        assert_eq!(disk.items[0].kind, Kind::Rust);
        assert_eq!(disk.items[0].name, "TARGET");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn set_mtime(path: &Path, seconds: i64) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: seconds,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: seconds,
                tv_nsec: 0,
            },
        ];
        // SAFETY: c_path is NUL-terminated, times is a valid pair.
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat {}", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn newest_and_touched_follow_project_not_bloat() {
        let root = fixture("touched");
        write_file(&root.join("app/package.json"), 2);
        write_file(&root.join("app/src.rs"), 100);
        write_file(&root.join("app/node_modules/bundle.js"), 10_000);
        fs::create_dir_all(root.join("empty")).unwrap();
        set_mtime(&root.join("app/package.json"), 1_600_000_000);
        set_mtime(&root.join("app/src.rs"), 1_800_000_000);
        set_mtime(&root.join("app/node_modules/bundle.js"), 1_700_000_000);

        let disk = scan(&root);
        assert_eq!(disk.items.len(), 1, "items {:?}", disk.items);
        let item = &disk.items[0];
        // Own newest is the bundle; touched is the project's later
        // source change. The project folder's newest excludes the
        // bloat subtree entirely.
        assert_eq!(item.newest, 1_700_000_000);
        assert_eq!(item.touched, 1_800_000_000);
        let app = disk
            .root
            .children
            .iter()
            .find(|child| child.name == "app")
            .expect("app scanned");
        assert_eq!(app.newest, 1_800_000_000);
        // An empty folder's newest is 0, never its directory mtime.
        let empty = disk
            .root
            .children
            .iter()
            .find(|child| child.name == "empty")
            .expect("empty scanned");
        assert_eq!(empty.newest, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn protected_entries_withhold_folder_identity_not_item_identity() {
        let root = fixture("protected-entries");
        write_file(&root.join("app/package.json"), 2);
        write_file(&root.join("app/.hidden"), 10);
        write_file(&root.join("app/node_modules/bundle.js"), 10_000);
        let disk = scan(&root);
        let app = disk
            .root
            .children
            .iter()
            .find(|child| child.name == "app")
            .expect("app scanned");
        // Hidden entry: the project folder is protected and its
        // manual-cleanup identity is withheld.
        assert!(app.protected);
        assert_eq!(app.identity, EntryId::default());
        // The bloat item inside keeps its suggested-cleanup identity.
        assert_eq!(disk.items.len(), 1);
        assert_ne!(disk.items[0].identity.ino, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn metadata_errors_deny_the_folder_and_count_nothing() {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores permission bits; the fixture proves nothing.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = fixture("denied-meta");
        write_file(&root.join("locked/secret.bin"), 10_000);
        write_file(&root.join("open.bin"), 10_000);
        // Readable but not executable: names list, stats fail EACCES.
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o444)).unwrap();
        let disk = scan(&root);
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        let locked = disk
            .root
            .children
            .iter()
            .find(|child| child.name == "locked")
            .expect("locked scanned");
        assert!(locked.denied, "locked {locked:?}");
        assert!(locked.incomplete);
        assert!(disk.root.incomplete);
        assert!(disk.denied >= 1);
        // The unreadable entry is not counted as a file.
        assert_eq!(disk.files, 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_is_denied_and_empty() {
        let root = fixture("root-link");
        write_file(&root.join("real/big.bin"), 50_000);
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("real"), &link).unwrap();
        let disk = scan(&link);
        assert!(disk.root.denied);
        assert!(disk.root.incomplete);
        assert_eq!(disk.files, 0);
        assert_eq!(disk.root.bytes, 0);
        assert!(disk.items.is_empty());
        assert_eq!(disk.root.path, link);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_check_is_against_the_parent_device() {
        assert!(entry_mounted(10, 11, false), "other device mounts");
        assert!(!entry_mounted(10, 10, false), "same device is local");
        assert!(entry_mounted(10, 10, true), "bind mount root mounts");
        assert!(
            !entry_mounted(0, 11, false),
            "unknown parent never mounts by device"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mounted_directory_gets_no_child_node() {
        // /dev/pts is a separate mount on typical Linux; when the
        // fixture shape is absent this proves nothing and passes.
        let dev = Path::new("/dev");
        let pts = dev.join("pts");
        let (Ok(dev_meta), Ok(pts_meta)) = (fs::metadata(dev), fs::metadata(&pts)) else {
            return;
        };
        if device_of(&dev_meta) == device_of(&pts_meta) {
            return;
        }
        let disk = scan(dev);
        assert!(
            disk.root.children.iter().all(|child| child.name != "pts"),
            "mounted pts must not be a child node"
        );
        assert!(disk.root.incomplete, "mount marks the root incomplete");
    }

    #[cfg(target_os = "linux")]
    fn device_of(meta: &fs::Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;
        meta.dev()
    }

    #[test]
    fn windows_markers_only_count_on_non_skipped_entries() {
        assert!(win_marker_counts(Some(0x10), "Cargo.toml"));
        assert!(win_marker_counts(Some(0), "target"));
        // Reparse point, offline, recall: no marks.
        for attrs in [0x400u32, 0x1000, 0x0004_0000, 0x0040_0000] {
            assert!(!win_marker_counts(Some(attrs), "Cargo.toml"), "{attrs:#x}");
        }
        // Volume system folders and unknown attributes: no marks.
        assert!(!win_marker_counts(Some(0x10), "$Recycle.Bin"));
        assert!(!win_marker_counts(Some(0x10), "System Volume Information"));
        assert!(!win_marker_counts(None, "Cargo.toml"));
    }

    #[test]
    fn zero_byte_items_are_listed_but_never_summed() {
        let mut tree = empty_node(Path::new("/work/wt"), "wt");
        tree.linked = true;
        let mut cache = empty_node(Path::new("/work/cache"), "cache");
        cache.category = Some(Kind::Caches);
        let mut root = empty_node(Path::new("/work"), "work");
        root.children = vec![tree, cache];
        let disk = build_disk(root, false);
        // Both zero-byte items are kept, the worktree included.
        assert_eq!(disk.items.len(), 2, "items {:?}", disk.items);
        assert_eq!(disk.linked_worktrees, 1);
        assert_eq!(disk.sums[Kind::Tree.index()].count, 0);
        assert_eq!(disk.sums[Kind::Caches.index()].count, 0);
        assert_eq!(disk.bloat_bytes, 0);
    }

    #[test]
    fn worktree_inside_cache_and_trash_stays_visible() {
        let root = fixture("tree-in-cache");
        // Ordinary cache holding a linked worktree: the cache is
        // suppressed, the worktree surfaces.
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::write(root.join("cache/CACHEDIR.TAG"), CACHE_TAG_HEADER).unwrap();
        fs::create_dir_all(root.join("cache/wt")).unwrap();
        fs::write(
            root.join("cache/wt/.git"),
            "gitdir: /elsewhere/main/.git/worktrees/wt\n",
        )
        .unwrap();
        write_file(&root.join("cache/wt/file.bin"), 20_000);
        // Worktree inside a cache inside the Trash: both enclosing
        // folders are non-suggested, the worktree still surfaces.
        fs::create_dir_all(root.join("Users/me/.Trash/inner")).unwrap();
        fs::write(
            root.join("Users/me/.Trash/inner/CACHEDIR.TAG"),
            CACHE_TAG_HEADER,
        )
        .unwrap();
        fs::create_dir_all(root.join("Users/me/.Trash/inner/wt2")).unwrap();
        fs::write(
            root.join("Users/me/.Trash/inner/wt2/.git"),
            "gitdir: /elsewhere/main/.git/worktrees/wt2\n",
        )
        .unwrap();
        write_file(&root.join("Users/me/.Trash/inner/wt2/file.bin"), 20_000);

        let disk = scan(&root);
        let trees: Vec<&Item> = disk.items.iter().filter(|i| i.kind == Kind::Tree).collect();
        assert_eq!(trees.len(), 2, "items {:?}", disk.items);
        assert!(
            disk.items.iter().all(|i| i.kind != Kind::Caches),
            "enclosing caches are not suggested: {:?}",
            disk.items
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// One synthetic `getattrlistbulk` record carrying every
    /// attribute upstream requests, for the pure decoder tests.
    fn bulk_record(
        name: &str,
        objtype: u32,
        flags: u32,
        mounted: u32,
        links: u32,
        clones: u32,
    ) -> Vec<u8> {
        // Fixed part: header 24, error 4, name reference 8, device 4,
        // object type 4, modtime 16, flags 4, inode 8, mount status
        // 4, link count 4, allocated size 8, clone ID 8, clone
        // reference count 4 = 100 bytes, then the name and its NUL.
        let name_at = 100usize;
        let len = name_at + name.len() + 1;
        let mut raw = vec![0u8; len];
        let put32 = |raw: &mut Vec<u8>, at: usize, value: u32| {
            raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        let put64 = |raw: &mut Vec<u8>, at: usize, value: u64| {
            raw[at..at + 8].copy_from_slice(&value.to_le_bytes());
        };
        put32(&mut raw, 0, len as u32);
        // common: error | name | device | objtype | modtime | flags | fileid
        put32(
            &mut raw,
            4,
            0x2000_0000 | 0x1 | 0x2 | 0x8 | 0x400 | 0x4_0000 | 0x200_0000,
        );
        put32(&mut raw, 12, 0x4); // dir: mount status
        put32(&mut raw, 16, 0x5); // file: link count | allocated size
        put32(&mut raw, 20, 0x1100); // more: clone ID | clone refcount
        put32(&mut raw, 24, 0); // error: none
        // Name reference at 28: offset is relative to the field.
        put32(&mut raw, 28, (name_at - 28) as u32);
        put32(&mut raw, 32, (name.len() + 1) as u32);
        put32(&mut raw, 36, 0x100_0005); // device
        put32(&mut raw, 40, objtype);
        put64(&mut raw, 44, 1_700_000_000); // modtime seconds
        put32(&mut raw, 52, 123_456_789); // modtime nanos
        put32(&mut raw, 60, flags);
        put64(&mut raw, 64, 424_242); // inode
        put32(&mut raw, 72, mounted);
        put32(&mut raw, 76, links);
        put64(&mut raw, 80, 8192); // allocated size
        put64(&mut raw, 88, 777); // clone ID
        put32(&mut raw, 96, clones);
        raw[name_at..name_at + name.len()].copy_from_slice(name.as_bytes());
        raw
    }

    #[test]
    fn bulk_decoder_reads_every_attribute() {
        let raw = bulk_record("clone.bin", 1, 0, 0, 1, 3);
        let (entry, next) = decode_bulk_entry(&raw, 0).expect("record decodes");
        assert_eq!(next, raw.len());
        assert_eq!(entry.name, b"clone.bin");
        assert!(!entry.failed && entry.regular && !entry.dir && !entry.mounted);
        assert_eq!(entry.device, 0x100_0005);
        assert_eq!(entry.ino, 424_242);
        assert_eq!(entry.modified, 1_700_000_000);
        assert_eq!(entry.nanos, 123_456_789);
        assert_eq!(entry.links, 1);
        assert_eq!(entry.bytes, 8192);
        assert_eq!(entry.clone_id, 777);
        assert_eq!(entry.clones, 3);
        // A clone keys on (device, clone ID) and protects its folder.
        assert_eq!(entry.shared_key(), Some((0x100_0005, 777)));
        assert!(entry.clone_protected());
        assert!(entry.protected());
        assert!(!entry.skip());

        // A hard link keys on (device, inode); a plain file is not
        // shared; a directory never is, whatever its counts say.
        let (hard, _) = decode_bulk_entry(&bulk_record("hard.bin", 1, 0, 0, 2, 1), 0).unwrap();
        assert_eq!(hard.shared_key(), Some((0x100_0005, 424_242)));
        assert!(!hard.clone_protected());
        let (plain, _) = decode_bulk_entry(&bulk_record("plain.bin", 1, 0, 0, 1, 1), 0).unwrap();
        assert_eq!(plain.shared_key(), None);
        assert!(!plain.protected());
        let (dir, _) = decode_bulk_entry(&bulk_record("folder", 2, 0, 1, 5, 9), 0).unwrap();
        assert!(dir.dir && dir.mounted && dir.skip());
        assert_eq!(dir.shared_key(), None);

        // Dataless entries skip; hidden names protect (but the
        // containing folder still lists them).
        let (cloud, _) =
            decode_bulk_entry(&bulk_record("cloud.bin", 1, DATALESS, 0, 1, 1), 0).unwrap();
        assert!(cloud.skip());
        let (hidden, _) = decode_bulk_entry(&bulk_record(".hidden", 1, 0, 0, 1, 1), 0).unwrap();
        assert!(hidden.protected());
        let (store, _) = decode_bulk_entry(&bulk_record(".DS_Store", 1, 0, 0, 1, 1), 0).unwrap();
        assert!(!store.protected());
    }

    #[test]
    fn bulk_decoder_rejects_truncated_and_failed_records() {
        let raw = bulk_record("a.bin", 1, 0, 0, 1, 1);
        // Every truncation of the record is refused, never guessed.
        for cut in [0, 3, 10, 23, 40, 99, raw.len() - 1] {
            assert_eq!(decode_bulk_entry(&raw[..cut], 0), None, "cut {cut}");
        }
        // A length that overruns the buffer, and one too small for
        // the header, are refused.
        let mut overrun = raw.clone();
        overrun[0..4].copy_from_slice(&10_000u32.to_le_bytes());
        assert_eq!(decode_bulk_entry(&overrun, 0), None);
        let mut tiny = raw.clone();
        tiny[0..4].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(decode_bulk_entry(&tiny, 0), None);
        // A name reference pointing outside the record is refused.
        let mut bad_name = raw.clone();
        bad_name[28..32].copy_from_slice(&10_000u32.to_le_bytes());
        assert_eq!(decode_bulk_entry(&bad_name, 0), None);

        // An error attribute, and a missing object type, decode as
        // failed entries the listing counts as denied.
        let mut errored = raw.clone();
        errored[24..28].copy_from_slice(&13u32.to_le_bytes());
        let (entry, _) = decode_bulk_entry(&errored, 0).unwrap();
        assert!(entry.failed);
        let mut untyped = raw.clone();
        let common = u32::from_le_bytes(untyped[4..8].try_into().unwrap()) & !0x8;
        untyped[4..8].copy_from_slice(&common.to_le_bytes());
        let (entry, _) = decode_bulk_entry(&untyped, 0).unwrap();
        assert!(entry.failed);

        // A batch keeps the records before a malformed one.
        let mut batch = bulk_record("one.bin", 1, 0, 0, 1, 1);
        batch.extend_from_slice(&raw[..40]);
        let (entries, complete) = decode_bulk_batch(&batch, 2);
        assert_eq!(entries.len(), 1);
        assert!(!complete);
        let (entries, complete) = decode_bulk_batch(&batch, 1);
        assert_eq!(entries.len(), 1);
        assert!(complete);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_clones_count_once_and_protect_the_folder() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let root = fixture("clones");
        write_file(&root.join("a.bin"), 1_000_000);
        fs::create_dir_all(root.join("sub")).unwrap();
        // Two clones of the same file, one beside it and one below.
        for dest in [root.join("b.bin"), root.join("sub/c.bin")] {
            let src = CString::new(root.join("a.bin").as_os_str().as_bytes()).unwrap();
            let dst = CString::new(dest.as_os_str().as_bytes()).unwrap();
            // SAFETY: both paths are NUL-terminated; clonefile
            // creates the destination as a clone of the source.
            let rc = unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) };
            if rc != 0 {
                // The volume cannot clone (not APFS, or a restricted
                // runner): report clearly and leave the dedupe
                // unproven here rather than claim it. The synthetic
                // decoder tests above still cover the keying rules;
                // whether this gate is acceptable is the
                // coordinator's call.
                eprintln!(
                    "clonefile unavailable ({}): APFS clone dedupe unproven on this volume",
                    std::io::Error::last_os_error()
                );
                let _ = fs::remove_dir_all(&root);
                return;
            }
        }
        let disk = scan(&root);
        assert_eq!(disk.files, 3);
        // Counted once, not three times.
        assert!(
            disk.root.bytes >= 1_000_000 && disk.root.bytes < 1_500_000,
            "bytes {}",
            disk.root.bytes
        );
        // Clone protection withholds the folder identity, and the
        // clone files carry no identity of their own.
        assert_eq!(disk.root.identity, EntryId::default());
        assert!(
            disk.root
                .loose
                .iter()
                .all(|file| file.identity == EntryId::default())
        );
        let _ = fs::remove_dir_all(&root);
    }
}
