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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(windows)]
use super::cargo::{
    ConfigEntry, configured_target_exact, win_cache_tag_exact, win_cargo_alias_marks,
    win_case_flags,
};
use super::classify::{
    Cleanup, KINDS, Kind, MARK_BARE, MARK_CACHE_TAG, MARK_GIT, classify, holds_projects, mark_of,
};
#[cfg(windows)]
use super::classify::{MARK_CARGO, MARK_WIN_CARGO_TARGET, windows_project_root};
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
    // The bulk listing reports mount status directly on macOS, so
    // the root device comparison only runs elsewhere.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    root_dev: u64,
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
#[cfg_attr(target_os = "macos", allow(dead_code))]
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
    /// from manual cleanup. The scan applies the clone part of this
    /// rule to the folder identity (see `scan_dir`); the rest stays
    /// recorded here for parity, because this port's single identity
    /// field also carries the suggested-item identity, which upstream
    /// does not withhold for a hidden file inside a cache.
    #[allow(dead_code)]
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
        entry.modified = seconds.clamp(0, i64::from(u32::MAX)) as u64;
        entry.nanos = u32_at(raw, q + 8, end)?;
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
    (entries, true)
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
/// that name does not make its folder a cache (upstream
/// `valid_cache_tag`, which also rechecks the opened file is the
/// inode the enumeration saw; `expected_ino` carries that check when
/// the bulk listing supplied one).
fn valid_cache_tag(path: &Path, expected_ino: Option<u64>) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {
            #[cfg(unix)]
            if let Some(ino) = expected_ino {
                use std::os::unix::fs::MetadataExt;
                if ino == 0 || meta.ino() != ino {
                    return false;
                }
            }
            #[cfg(not(unix))]
            let _ = expected_ino;
        }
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
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_mount_root(_path: &Path) -> bool {
    false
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
    /// The entry's metadata could not be read (non-macOS loose
    /// entries): counted nowhere, as before.
    unreadable: bool,
    /// Windows file attributes, or `None` when they could not be
    /// read; both the skip rules and alias collection judge by them.
    #[cfg(windows)]
    win_attrs: Option<u32>,
}

/// List `path` with `read_dir` (every platform except macOS).
/// `None` when the folder cannot be read at all: a denied folder.
#[cfg(not(target_os = "macos"))]
fn list_entries(path: &Path) -> Option<Vec<ListedEntry>> {
    let read = fs::read_dir(path).ok()?;
    let mut entries = Vec::new();
    for entry in read.filter_map(|e| e.ok()) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        #[cfg(windows)]
        let win_attrs = {
            use std::os::windows::fs::MetadataExt;
            entry.metadata().ok().map(|meta| meta.file_attributes())
        };
        if file_type.is_dir() {
            entries.push(ListedEntry {
                name,
                path: entry_path,
                is_dir: true,
                regular: false,
                bytes: 0,
                modified: 0,
                identity: None,
                shared_key: None,
                mounted: false,
                dataless: false,
                clone_protected: false,
                bulk: false,
                unreadable: false,
                #[cfg(windows)]
                win_attrs,
            });
            continue;
        }
        // Loose entry: regular file, symlink (never followed), or
        // other. Its metadata is the link's own, never the target's.
        let (bytes, modified, identity, shared_key, unreadable) = match entry.metadata() {
            Ok(meta) => {
                #[cfg(unix)]
                let shared_key = {
                    use std::os::unix::fs::MetadataExt;
                    (file_type.is_file() && meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
                };
                #[cfg(not(unix))]
                let shared_key = None;
                (
                    allocated(&meta),
                    modified_secs(&meta),
                    Some(entry_id_of(&meta)),
                    shared_key,
                    false,
                )
            }
            Err(_) => (0, 0, None, None, true),
        };
        entries.push(ListedEntry {
            name,
            path: entry_path,
            is_dir: false,
            regular: file_type.is_file(),
            bytes,
            modified,
            identity,
            shared_key,
            mounted: false,
            dataless: false,
            clone_protected: false,
            bulk: false,
            unreadable,
            #[cfg(windows)]
            win_attrs,
        });
    }
    Some(entries)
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
fn list_entries(path: &Path) -> (Vec<ListedEntry>, bool) {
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
    let mut buffer = vec![0u8; 256 * 1024];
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
                unreadable: false,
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
        None,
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

/// A zeroed node for a folder that could not be scanned at all
/// (scan worker panic containment).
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
/// identity is withheld and no cleanup path can move it.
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
    cleanup: Cleanup,
    ctx: &Context,
) -> (Node, bool) {
    let mut node = Node {
        name: name.to_string(),
        path: path.to_path_buf(),
        bytes: 0,
        files: 0,
        denied: false,
        incomplete: false,
        modified: identity
            .map(|id| id.seconds)
            .unwrap_or_else(|| fs::metadata(path).map(|m| modified_secs(&m)).unwrap_or(0)),
        newest: 0,
        category: None,
        contains_checkout: false,
        identity: identity.unwrap_or_else(|| entry_id(path)),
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
    if ctx.cancelled() || depth > 256 {
        // Depth cap: pathologically deep trees must not overflow
        // the scan thread stack (uncatchable abort).
        node.incomplete = true;
        return (node, false);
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
            return (node, false);
        }
    }

    // macOS lists with `getattrlistbulk` and keeps the entries found
    // before a failure, marking the folder denied; elsewhere an
    // unreadable folder is denied and empty, as before.
    #[cfg(target_os = "macos")]
    let (entries, listing_denied) = list_entries(path);
    #[cfg(not(target_os = "macos"))]
    let (entries, listing_denied) = match list_entries(path) {
        Some(entries) => (entries, false),
        None => {
            node.denied = true;
            node.incomplete = true;
            return (node, false);
        }
    };
    if listing_denied {
        node.denied = true;
        node.incomplete = true;
    }

    // Marker files in this folder decide what it and its children are.
    // Inside managed data the generic rules never apply (upstream
    // suppresses marks there), so a GPUCache in the Nix store is not
    // a separate cache item.
    let mut own_marks: u16 = 0;
    #[cfg(windows)]
    let mut aliases: u16 = 0;
    if cleanup == Cleanup::Normal {
        for entry in &entries {
            let mark = mark_of(&entry.name, entry.regular);
            // Windows alias names are collected from entries the
            // scan did not skip, and promoted after the loop only
            // when this directory is proven case-insensitive
            // (upstream `list_windows` + `win_cargo_alias_marks`).
            #[cfg(windows)]
            if entry.win_attrs.is_some_and(|attrs| !win_skip(attrs)) && !win_skip_name(&entry.name)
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
            // A CACHEDIR.TAG only counts with its signature verified
            // and, on macOS, never when dataless: opening it would
            // download it. The name alone (or a directory with that
            // name) is not a cache.
            if mark == MARK_CACHE_TAG {
                if entry.regular
                    && !entry.dataless
                    && valid_cache_tag(&entry.path, entry.identity.map(|id| id.ino))
                {
                    node.cache_tag = true;
                } else {
                    continue;
                }
            }
            if mark == MARK_GIT
                && entry.regular
                && !entry.dataless
                && let Some(gitdir) = linked_gitdir(path)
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

    let mut subdirs: Vec<&ListedEntry> = Vec::new();
    let mut own_clone_protected = false;
    for entry in &entries {
        // Windows: reparse/offline/recall entries and the volume
        // system folders are omitted entirely — not counted, not
        // recursed into — and the parent is marked incomplete so
        // its total never claims to be the whole folder. Attributes
        // come from the entry's own metadata (no link followed).
        #[cfg(windows)]
        if entry.win_attrs.is_none_or(win_skip) || win_skip_name(&entry.name) {
            node.incomplete = true;
            continue;
        }
        if entry.is_dir {
            if entry.bulk && (entry.mounted || entry.dataless) {
                // Mounted or dataless folder: never enumerated, no
                // child node, ancestors incomplete (upstream
                // `skip_entry` on a directory).
                node.incomplete = true;
                continue;
            }
            subdirs.push(entry);
            continue;
        }
        if entry.unreadable {
            continue;
        }
        // Loose entry: regular file, symlink (never followed), or
        // other. Upstream counts every non-directory entry, dataless
        // and mounted ones included, and marks the folder skipped
        // (incomplete here) for those.
        if entry.bulk && (entry.mounted || entry.dataless) {
            node.incomplete = true;
        }
        if entry.clone_protected {
            own_clone_protected = true;
        }
        let mut bytes = entry.bytes;
        node.files += 1;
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
        node.bytes += bytes;
        // A bulk-listed file keeps its identity only when upstream
        // records one (`file_ids`): a plain regular file with one
        // link, one clone, no mount or dataless flag, and a real
        // device/inode. A clone file can therefore never be picked
        // for manual cleanup. Other listings keep their identity
        // exactly as before.
        let identity = if entry.bulk
            && (!entry.regular
                || entry.shared_key.is_some()
                || entry.mounted
                || entry.dataless
                || entry
                    .identity
                    .is_none_or(|id| id.device == 0 || id.ino == 0))
        {
            EntryId::default()
        } else {
            entry.identity.unwrap_or_default()
        };
        node.loose.push(FileNode {
            name: entry.name.clone(),
            path: entry.path.clone(),
            bytes,
            modified: entry.modified,
            identity,
        });
    }

    // Recurse into subdirectories; fan out near the top of the tree.
    let scan_child = |entry: &ListedEntry| -> (Node, bool) {
        let child_path = entry.path.as_path();
        // The mount check by device/statx is the non-macOS rule; the
        // bulk listing already reported mount status on macOS.
        #[cfg(not(target_os = "macos"))]
        if let Some(meta) = fs::metadata(child_path).ok()
            && ((ctx.root_dev != 0 && device(&meta) != ctx.root_dev) || is_mount_root(child_path))
        {
            // Mounted subdirectory: skip it, mark incomplete.
            return (
                Node {
                    name: entry.name.clone(),
                    path: entry.path.clone(),
                    bytes: 0,
                    files: 0,
                    denied: false,
                    incomplete: true,
                    modified: modified_secs(&meta),
                    newest: modified_secs(&meta),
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
                },
                false,
            );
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
            &entry.name,
            name,
            parent,
            own_marks,
            child_project,
            child_inside,
            false,
            depth + 1,
            entry.identity,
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
        emit_snapshot(&node, own_marks, &progress);
        for (index, entry) in subdirs.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            let (child, protected) = scan_child(entry);
            child_clone_protected |= protected;
            node.children.push(child);
            let last = index + 1 == subdirs.len();
            if last || last_emit.elapsed() >= Duration::from_millis(100) {
                emit_snapshot(&node, own_marks, &progress);
                last_emit = Instant::now();
            }
        }
    } else if depth < 2 && subdirs.len() > 1 {
        let children: Vec<(Node, bool)> = std::thread::scope(|scope| {
            let handles: Vec<_> = subdirs
                .iter()
                .map(|entry| scope.spawn(|| scan_child(entry)))
                .collect();
            handles
                .into_iter()
                .zip(subdirs.iter())
                .map(|(h, entry)| {
                    // One panicking subtree must not kill the scan:
                    // it lands as a denied/incomplete folder.
                    h.join().unwrap_or_else(|_| {
                        let mut node = empty_node(&entry.path, &entry.name);
                        node.denied = true;
                        node.incomplete = true;
                        (node, false)
                    })
                })
                .collect()
        });
        for (child, protected) in children {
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

    node.contains_checkout =
        own_marks & MARK_GIT != 0 || node.children.iter().any(|c| c.contains_checkout);
    node.contains_managed = node.managed_data || node.children.iter().any(|c| c.contains_managed);
    for child in &node.children {
        node.bytes = node.bytes.saturating_add(child.bytes);
        node.files = node.files.saturating_add(child.files);
        node.newest = node.newest.max(child.newest);
        if child.incomplete {
            node.incomplete = true;
        }
    }
    node.children
        .sort_by_key(|child| std::cmp::Reverse(child.bytes));
    node.loose.sort_by_key(|file| std::cmp::Reverse(file.bytes));
    // Clone protection withholds the folder identity (upstream
    // `folder_ids` + protected propagation): the folder stays listed
    // with its measured size, but manual selection refuses it and
    // suggested-cleanup revalidation cannot match it, so it never
    // moves. Ancestors inherit the protection the same way.
    let clone_protected = own_clone_protected || child_clone_protected;
    if clone_protected {
        node.identity = EntryId::default();
    }
    (node, clone_protected)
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
