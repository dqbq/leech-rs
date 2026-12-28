//! The macOS menu-bar summary: the last completed "This Mac" scan,
//! reduced to four numbers and stored as a plist.
//!
//! Ported from upstream `packaging/menu.m` (`leech_save_summary`,
//! `leech_clear_summary`, `sizeText`, `scanAge`, the meter maths in
//! `refresh:`) and `Disk.menu_totals` / `Disk.menu_scope` /
//! `save_summary` in `main.blood`. Upstream stores the summary with
//! `NSDictionary writeToFile:atomically:` under
//! `~/Library/Application Support/com.github.cyriltovena.leech/
//! this-mac.plist`; here the bundle id is ours
//! (`com.github.turjaun985123.leech-rs`, matching `Info.plist`) and
//! the plist XML is written and parsed by hand, std-only. No
//! filenames are stored: date, free space at scan time, cleanup
//! estimate, Trash bytes and a partial flag, exactly as upstream.
//!
//! Two upstream behaviours are load-bearing and kept:
//!
//! - Saving is gated on the support directory already existing.
//!   The directory is created only when the user opts into the menu
//!   bar ([`prepare_support_dir`]); a plain map scan of This Mac
//!   must not create it, and silently keeps nothing when it is
//!   absent (upstream returns success in that case).
//! - Only a full data-volume scan may replace the estimate
//!   ([`menu_scope`]); folder scans leave it unchanged.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::classify::Kind;
use super::scan::Disk;

/// Where the files of `/` really are on macOS (upstream
/// `real_root("/")`). The display root stays `/`; scans of This
/// Mac walk the data volume so everything outside macOS itself is
/// found once, under its usual path. `crate::platform::real_root`
/// is the mapping; this is the constant both sides agree on.
pub const DATA_VOLUME: &str = "/System/Volumes/Data";

/// Application Support folder name: our bundle identifier, as in
/// `packaging/macos/Info.plist`.
pub const SUPPORT_DIR_NAME: &str = "com.github.turjaun985123.leech-rs";

/// Summary file inside the support directory (upstream name).
pub const SUMMARY_FILE: &str = "this-mac.plist";

/// Singleton lock file inside the support directory (upstream
/// `menu.lock`).
pub const LOCK_FILE: &str = "menu.lock";

/// A free-space drop of at least this many bytes since the stored
/// scan makes the panel suggest a rescan (upstream: 10 GB decimal).
pub const RESCAN_DROP_BYTES: u64 = 10_000_000_000;

/// The stored summary of one completed This Mac scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// When the scan finished, Unix seconds (upstream `NSDate`).
    pub date: u64,
    /// Free space available when the scan finished.
    pub free: u64,
    /// Cleanup estimate: draining items, Trash excluded.
    pub cleanup: u64,
    /// Bytes already in the Trash, kept separate.
    pub trash: u64,
    /// The scan missed some paths (root incomplete).
    pub partial: bool,
}

/// Upstream `Disk.menu_totals`: use the finished candidate list as
/// scanned. Map filters, worktrees and personal selections must
/// never change the menu estimate, so this reads `disk.items`
/// directly and ignores any selection state. Inspect-only items
/// (managed trees, worktrees) are excluded; draining kinds count
/// as cleanup, `Trash` counts separately, `Tree` not at all.
///
/// Upstream also skips `gone` items; this port has no `gone` flag
/// on `Item` — drained items leave the list instead — so there is
/// nothing extra to skip here.
pub fn menu_totals(disk: &Disk) -> (u64, u64) {
    let (mut cleanup, mut trash) = (0u64, 0u64);
    for item in &disk.items {
        if item.inspect_only {
            continue;
        }
        if item.kind.drains() {
            cleanup = cleanup.saturating_add(item.bytes);
        } else if item.kind == Kind::Trash {
            trash = trash.saturating_add(item.bytes);
        }
    }
    (cleanup, trash)
}

/// Only a full data-volume scan can replace the This Mac estimate
/// (upstream `Disk.menu_scope`).
pub fn menu_scope(disk: &Disk) -> bool {
    menu_scope_for(&disk.root.path, cfg!(target_os = "macos"))
}

/// [`menu_scope`] with the platform spelled out, so the rule is
/// testable on every CI runner.
pub fn menu_scope_for(root: &Path, macos: bool) -> bool {
    macos && root == Path::new(DATA_VOLUME)
}

/// The summary a finished scan may store, or `None` when it must
/// not replace the estimate: wrong scope, or a root that came back
/// incomplete with nothing under it (upstream `save_summary`
/// returns 1 for both; the caller maps `None` to that failure).
/// `free` is the free space read at save time; upstream refuses to
/// save when capacity is unavailable, which the caller checks
/// before calling this.
pub fn summary_for_disk(disk: &Disk, free: u64, now: u64) -> Option<Summary> {
    summary_for_disk_on(disk, free, now, cfg!(target_os = "macos"))
}

/// [`summary_for_disk`] with the platform spelled out for tests.
pub fn summary_for_disk_on(disk: &Disk, free: u64, now: u64, macos: bool) -> Option<Summary> {
    if !menu_scope_for(&disk.root.path, macos) {
        return None;
    }
    if disk.root.incomplete && disk.root.children.is_empty() {
        return None;
    }
    let (cleanup, trash) = menu_totals(disk);
    Some(Summary {
        date: now,
        free,
        cleanup,
        trash,
        partial: disk.root.incomplete,
    })
}

/// A home directory the summary paths may be built under: absolute
/// and not `/` itself (upstream `prepareCache` /
/// `leech_clear_summary` guard). A relative or root `HOME` would
/// put the summary somewhere the user never opted into.
pub fn valid_home(home: &Path) -> bool {
    home.is_absolute() && home != Path::new("/")
}

/// `~/Library/Application Support/<bundle id>`, or `None` when
/// `home` fails [`valid_home`].
pub fn support_dir(home: &Path) -> Option<PathBuf> {
    if !valid_home(home) {
        return None;
    }
    Some(
        home.join("Library")
            .join("Application Support")
            .join(SUPPORT_DIR_NAME),
    )
}

/// The summary plist path under `home`, if `home` is usable.
pub fn summary_path(home: &Path) -> Option<PathBuf> {
    support_dir(home).map(|dir| dir.join(SUMMARY_FILE))
}

/// The menu-bar singleton lock path under `home`, if usable.
pub fn lock_path(home: &Path) -> Option<PathBuf> {
    support_dir(home).map(|dir| dir.join(LOCK_FILE))
}

/// Whether `dir` is a real directory and not a symlink to one. A
/// symlinked support directory would let whoever planted the link
/// choose where the summary (and the menu lock beside it) is written
/// and read from, so every entry point refuses it instead of
/// following it. A missing directory is not a symlink; callers
/// decide what absence means (opt-in gate vs. create).
fn support_dir_is_real(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata.file_type().is_dir(),
        Err(_) => false,
    }
}

/// Whether `dir` exists as a symlink (to anything). Distinct from
/// "missing" and from "real directory": the refusal case.
fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn symlinked_support_dir() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "support directory is a symlink; refusing to follow it",
    )
}

/// Create the support directory (upstream `prepareCache`): the
/// opt-in moment. `0700` on Unix, as upstream. An existing
/// directory keeps its permissions. A symlinked support directory
/// is refused, before and after creation (the re-check narrows the
/// swap window between `create_dir_all` and use).
pub fn prepare_support_dir(home: &Path) -> io::Result<PathBuf> {
    let dir = support_dir(home)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unusable home directory"))?;
    if is_symlink(&dir) {
        return Err(symlinked_support_dir());
    }
    #[cfg(unix)]
    let existed = support_dir_is_real(&dir);
    fs::create_dir_all(&dir)?;
    if is_symlink(&dir) || !support_dir_is_real(&dir) {
        return Err(symlinked_support_dir());
    }
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

/// Counter making atomic-write temp names unique within the process
/// even when two writes land in the same nanosecond.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// An unpredictable temp-file suffix. Not cryptographic — it does
/// not need to be: the temp file is created `O_EXCL`
/// ([`write_atomic_excl`]), so guessing the name only lets an
/// attacker pre-create it and force a retry with a fresh name,
/// never make us write through their file or symlink. Unpredictable
/// plus exclusive is what removes the old predictable
/// `.<name>.tmp-<pid>` symlink-planting window.
fn temp_suffix() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state =
        nanos ^ (u64::from(std::process::id()) << 32) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // xorshift64*: cheap avalanche so sequential counters do not
    // produce sequential names.
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    state.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Write `bytes` to `target` atomically: an `O_EXCL` temp file with
/// an unpredictable name in the same directory (`0600` on Unix),
/// synced, then renamed over `target`. A pre-planted file or
/// symlink at a guessed temp name is never followed — creation
/// fails and a fresh name is tried. The rename replaces `target`
/// itself (including a symlink at `target`), never its referent.
/// Shared by the summary plist and the update cache/preference
/// files, which have the same shape and the same threat.
pub(crate) fn write_atomic_excl(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "target has no parent directory",
        )
    })?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "leech-rs".to_owned());
    let mut last_error = None;
    for _ in 0..16 {
        let temp = dir.join(format!(".{name}.tmp-{:016x}", temp_suffix()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(mut file) => {
                let written = file.write_all(bytes).and_then(|()| file.sync_all());
                drop(file);
                match written.and_then(|()| fs::rename(&temp, target)) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        let _ = fs::remove_file(&temp);
                        return Err(error);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "no free temp file name")))
}

/// What [`save_summary`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The plist was written.
    Saved,
    /// The support directory does not exist: the user never opted
    /// into the menu bar, so nothing was kept. Upstream reports
    /// this as success.
    Skipped,
}

/// Store `summary` under `home`, gated on the support directory
/// already existing as a real directory. The write is atomic (an
/// `O_EXCL` temp file with an unpredictable name, renamed over the
/// plist; see [`write_atomic_excl`]), so a reader never sees half a
/// summary (upstream `writeToFile:atomically:YES`) and a planted
/// temp symlink is never followed. A symlinked support directory
/// is an error, not a skip: the user opted in, but the directory
/// they opted into has been replaced.
pub fn save_summary(home: &Path, summary: &Summary) -> io::Result<SaveOutcome> {
    let dir = support_dir(home)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unusable home directory"))?;
    if is_symlink(&dir) {
        return Err(symlinked_support_dir());
    }
    if !support_dir_is_real(&dir) {
        return Ok(SaveOutcome::Skipped);
    }
    write_atomic_excl(&dir.join(SUMMARY_FILE), summary.to_plist().as_bytes())?;
    Ok(SaveOutcome::Saved)
}

/// Largest summary plist read back. Real summaries are a few
/// hundred bytes; anything bigger is not one of ours.
const MAX_SUMMARY_BYTES: u64 = 64 * 1024;

/// The stored summary under `home`, or `None` when there is none,
/// the support directory or the plist itself is a symlink, the
/// file is oversize, or it does not parse as one (see
/// [`Summary::from_plist`]).
pub fn load_summary(home: &Path) -> Option<Summary> {
    let dir = support_dir(home)?;
    if !support_dir_is_real(&dir) {
        return None;
    }
    let path = dir.join(SUMMARY_FILE);
    if is_symlink(&path) {
        return None;
    }
    let file = fs::File::open(&path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_SUMMARY_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_SUMMARY_BYTES {
        return None;
    }
    Summary::from_plist(&String::from_utf8(bytes).ok()?)
}

/// Forget the stored summary (upstream `leech_clear_summary`,
/// called after items move to Trash so the old estimate cannot
/// outlive the cleanup). A missing file or unusable home is
/// already the desired state. A symlinked support directory is
/// left entirely alone — deleting through it would remove a file
/// somewhere the user never opted into.
pub fn clear_summary(home: &Path) {
    if let Some(dir) = support_dir(home)
        && support_dir_is_real(&dir)
    {
        let _ = fs::remove_file(dir.join(SUMMARY_FILE));
    }
}

impl Summary {
    /// The plist XML upstream's `NSDictionary` write produces in
    /// shape: a dict with `date` (a plist date), `free`,
    /// `cleanup`, `trash` (integers) and `partial` (an integer,
    /// as upstream stores `@(partial)` from a `uint32_t`).
    pub fn to_plist(self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>cleanup</key>\n\
             \t<integer>{}</integer>\n\
             \t<key>date</key>\n\
             \t<date>{}</date>\n\
             \t<key>free</key>\n\
             \t<integer>{}</integer>\n\
             \t<key>partial</key>\n\
             \t<integer>{}</integer>\n\
             \t<key>trash</key>\n\
             \t<integer>{}</integer>\n\
             </dict>\n\
             </plist>\n",
            self.cleanup,
            plist_date(self.date),
            self.free,
            u8::from(self.partial),
            self.trash,
        )
    }

    /// Parse a summary plist, tolerantly about layout and extra
    /// keys, strictly about types: upstream checks `date` is an
    /// `NSDate` and the rest `NSNumber`s, and discards the whole
    /// summary otherwise. Here a value of the wrong plist type
    /// (a string where an integer belongs, a real, a negative
    /// integer, a missing key) is `None`, never a guess.
    /// `partial` also accepts `<true/>`/`<false/>`, since a
    /// boolean is an `NSNumber` to upstream's check.
    pub fn from_plist(text: &str) -> Option<Summary> {
        let date = match plist_value(text, "date")? {
            PlistValue::Date(text) => parse_plist_date(text)?,
            _ => return None,
        };
        let free = plist_u64(text, "free")?;
        let cleanup = plist_u64(text, "cleanup")?;
        let trash = plist_u64(text, "trash")?;
        let partial = match plist_value(text, "partial")? {
            PlistValue::Integer(value) => value != 0,
            PlistValue::Bool(value) => value,
            _ => return None,
        };
        Some(Summary {
            date,
            free,
            cleanup,
            trash,
            partial,
        })
    }
}

/// One plist value, classified by its element. Only the shapes a
/// summary can hold are distinguished; anything else is `Other`,
/// which every field rejects.
enum PlistValue<'a> {
    Integer(i128),
    Bool(bool),
    Date(&'a str),
    Other,
}

/// The value element following `<key>name</key>`, if present.
fn plist_value<'a>(text: &'a str, key: &str) -> Option<PlistValue<'a>> {
    let marker = format!("<key>{key}</key>");
    let rest = text[text.find(&marker)? + marker.len()..].trim_start();
    if let Some(inner) = element_inner(rest, "integer") {
        return Some(match inner.trim().parse::<i128>() {
            Ok(value) => PlistValue::Integer(value),
            Err(_) => PlistValue::Other,
        });
    }
    if let Some(inner) = element_inner(rest, "date") {
        return Some(PlistValue::Date(inner.trim()));
    }
    if rest.starts_with("<true/>") || rest.starts_with("<true />") {
        return Some(PlistValue::Bool(true));
    }
    if rest.starts_with("<false/>") || rest.starts_with("<false />") {
        return Some(PlistValue::Bool(false));
    }
    Some(PlistValue::Other)
}

/// The text inside `<tag>…</tag>` when `rest` starts with that
/// element.
fn element_inner<'a>(rest: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let inner = rest.strip_prefix(&open)?;
    let end = inner.find(&close)?;
    Some(&inner[..end])
}

/// A non-negative integer field, or `None` for any other shape.
fn plist_u64(text: &str, key: &str) -> Option<u64> {
    match plist_value(text, key)? {
        PlistValue::Integer(value) => u64::try_from(value).ok(),
        _ => None,
    }
}

/// Unix seconds as a plist date (`YYYY-MM-DDTHH:MM:SSZ`, UTC).
/// Civil-from-days after Howard Hinnant's algorithm; std has no
/// calendar, and the summary needs exactly one conversion.
fn plist_date(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
    )
}

/// A plist date back to Unix seconds. Only the UTC `Z` form
/// [`plist_date`] writes (and `NSDictionary` writes) is accepted;
/// offsets and fractional seconds are `None` rather than guessed.
fn parse_plist_date(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20 || bytes[19] != b'Z' || bytes[10] != b'T' {
        return None;
    }
    let field = |range: std::ops::Range<usize>| -> Option<u64> { text.get(range)?.parse().ok() };
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year = field(0..4)? as i64;
    let month = field(5..7)?;
    let day = field(8..10)?;
    let hour = field(11..13)?;
    let minute = field(14..16)?;
    let second = field(17..19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    // Round-trip through the forward conversion so impossible
    // dates (30 February) are rejected, not normalised.
    let unix = days as u64 * 86_400 + hour * 3600 + minute * 60 + second.min(59);
    if plist_date(unix) != text {
        return None;
    }
    Some(unix)
}

/// Days since 1970-01-01 to (year, month, day).
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month, day)
}

/// (year, month, day) to days since 1970-01-01.
fn days_from_civil(year: i64, month: u64, day: u64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Upstream menu `sizeText`: decimal units, coarser than the
/// map's `size_text` — whole GB from 10 GB, two-decimal TB, and
/// anything under a megabyte is `<1 MB` (never KB/B except zero).
pub fn size_text_menu(bytes: u64) -> String {
    if bytes >= 1_000_000_000_000 {
        format!("{:.2} TB", bytes as f64 / 1e12)
    } else if bytes >= 10_000_000_000 {
        format!("{:.0} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if bytes == 0 {
        "0 B".to_string()
    } else if bytes < 1_000_000 {
        "<1 MB".to_string()
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// Upstream `scanAge`: how long ago the stored scan ran.
pub fn scan_age(date: u64, now: u64) -> String {
    let seconds = now.saturating_sub(date);
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3600 {
        format!("{} min ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} h ago", seconds / 3600)
    } else {
        format!("{} d ago", seconds / 86_400)
    }
}

/// Meter fractions for the panel (upstream `refresh:`): `used` is
/// the burgundy share of the whole disk, `cleanup` the bright-red
/// estimate share. The red segment is drawn inside the used part,
/// so its visible width is `min(used, cleanup)`. A zero total
/// (capacity unavailable) is `(0.0, 0.0)`; free larger than total
/// reads as empty, as upstream's `MIN(free, total)` does.
pub fn meter_fractions(total: u64, free: u64, cleanup: u64) -> (f64, f64) {
    if total == 0 {
        return (0.0, 0.0);
    }
    let used = 1.0 - free.min(total) as f64 / total as f64;
    let cleanup = cleanup as f64 / total as f64;
    (used, cleanup)
}

/// Whether free space has dropped by [`RESCAN_DROP_BYTES`] or more
/// since the stored scan (upstream note: "Free space dropped by
/// 10 GB or more. Rescan?").
pub fn free_dropped(summary_free: u64, free: u64) -> bool {
    summary_free.saturating_sub(free) >= RESCAN_DROP_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::scan::{EntryId, Item, Node, Sum};

    fn node(path: &str, incomplete: bool, children: Vec<Node>) -> Node {
        Node {
            name: String::new(),
            path: PathBuf::from(path),
            bytes: 0,
            files: 0,
            denied: false,
            incomplete,
            protected: false,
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
            children,
            loose: Vec::new(),
        }
    }

    fn item(kind: Kind, bytes: u64, inspect_only: bool) -> Item {
        Item {
            path: PathBuf::from("/x"),
            name: String::new(),
            kind,
            bytes,
            newest: 0,
            touched: 0,
            inspect_only,
            configured: false,
            incomplete: false,
            contains_managed: false,
            identity: EntryId::default(),
        }
    }

    fn disk(root: Node, items: Vec<Item>) -> Disk {
        Disk {
            root,
            files: 0,
            denied: 0,
            nodes: 1,
            items,
            sums: [Sum::default(); 15],
            bloat_bytes: 0,
            linked_worktrees: 0,
            cancelled: false,
        }
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leech-rs-menu-summary-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp home");
        dir
    }

    #[test]
    fn menu_totals_separate_trash_and_skip_inspect_only() {
        // Upstream test shape: cleanup excludes Trash, manual
        // files and worktrees; inspect-only never counts.
        let d = disk(
            node(DATA_VOLUME, false, Vec::new()),
            vec![
                item(Kind::Node, 5_000_000, false),
                item(Kind::Caches, 2_000_000, false),
                item(Kind::Trash, 3_000_000, false),
                item(Kind::Tree, 9_000_000, false),
                item(Kind::Rust, 7_000_000, true),
                item(Kind::Trash, 1_000_000, true),
            ],
        );
        assert_eq!(menu_totals(&d), (7_000_000, 3_000_000));

        let empty = disk(node(DATA_VOLUME, false, Vec::new()), Vec::new());
        assert_eq!(menu_totals(&empty), (0, 0));
    }

    #[test]
    fn only_this_mac_is_in_scope() {
        assert!(menu_scope_for(Path::new(DATA_VOLUME), true));
        assert!(!menu_scope_for(Path::new(DATA_VOLUME), false));
        assert!(!menu_scope_for(Path::new("/"), true));
        assert!(!menu_scope_for(Path::new("/Users/me"), true));
        assert!(!menu_scope_for(Path::new("/Users/me/Downloads"), true));
        assert!(!menu_scope_for(
            Path::new("/System/Volumes/Data/Users"),
            true
        ));
    }

    #[test]
    fn summary_for_disk_gates_scope_and_empty_incomplete() {
        let items = vec![item(Kind::Node, 10, false), item(Kind::Trash, 4, false)];
        let whole = disk(node(DATA_VOLUME, false, Vec::new()), items.clone());
        let summary = summary_for_disk_on(&whole, 100, 42, true).expect("in scope");
        assert_eq!(
            summary,
            Summary {
                date: 42,
                free: 100,
                cleanup: 10,
                trash: 4,
                partial: false
            }
        );
        // Same scan off macOS, or of a folder: never stored.
        assert!(summary_for_disk_on(&whole, 100, 42, false).is_none());
        let folder = disk(node("/Users/me", false, Vec::new()), items.clone());
        assert!(summary_for_disk_on(&folder, 100, 42, true).is_none());

        // Incomplete with nothing under the root: refused.
        let empty_partial = disk(node(DATA_VOLUME, true, Vec::new()), Vec::new());
        assert!(summary_for_disk_on(&empty_partial, 100, 42, true).is_none());
        // Incomplete but with content: stored, flagged partial.
        let partial = disk(
            node(
                DATA_VOLUME,
                true,
                vec![node("/System/Volumes/Data/Users", false, Vec::new())],
            ),
            items,
        );
        let summary = summary_for_disk_on(&partial, 100, 42, true).expect("partial kept");
        assert!(summary.partial);
    }

    #[test]
    fn support_dir_guards_home() {
        let home = if cfg!(windows) {
            PathBuf::from(r"C:\Users\me")
        } else {
            PathBuf::from("/Users/me")
        };
        let expected = home
            .join("Library")
            .join("Application Support")
            .join("com.github.turjaun985123.leech-rs");
        assert_eq!(support_dir(&home), Some(expected.clone()));
        assert_eq!(support_dir(Path::new("/")), None);
        assert_eq!(support_dir(Path::new("relative/home")), None);
        assert_eq!(support_dir(Path::new("")), None);
        assert_eq!(summary_path(Path::new("/")), None);
        assert_eq!(lock_path(&home), Some(expected.join("menu.lock")));
    }

    #[test]
    fn plist_round_trips() {
        let summary = Summary {
            date: 1_767_225_600, // 2026-01-01T00:00:00Z
            free: 123_456_789_012,
            cleanup: 5_000_000_000,
            trash: 0,
            partial: true,
        };
        let text = summary.to_plist();
        assert!(text.contains("<date>2026-01-01T00:00:00Z</date>"), "{text}");
        assert_eq!(Summary::from_plist(&text), Some(summary));

        let epoch = Summary {
            date: 0,
            free: 0,
            cleanup: 0,
            trash: 0,
            partial: false,
        };
        assert!(epoch.to_plist().contains("1970-01-01T00:00:00Z"));
        assert_eq!(Summary::from_plist(&epoch.to_plist()), Some(epoch));
    }

    #[test]
    fn plist_parse_is_tolerant_of_layout_and_extra_keys() {
        // NSDictionary-shaped, keys in another order, an extra
        // key, boolean partial.
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>future</key><string>ignored</string>
<key>trash</key><integer>7</integer>
<key>partial</key><true/>
<key>cleanup</key>  <integer> 8 </integer>
<key>free</key><integer>9</integer>
<key>date</key><date>2026-12-26T12:33:10Z</date>
</dict></plist>"#;
        let summary = Summary::from_plist(text).expect("tolerant parse");
        assert_eq!(summary.trash, 7);
        assert_eq!(summary.cleanup, 8);
        assert_eq!(summary.free, 9);
        assert!(summary.partial);
        assert_eq!(plist_date(summary.date), "2026-12-26T12:33:10Z");
    }

    #[test]
    fn plist_parse_rejects_wrong_types() {
        let good = Summary {
            date: 1_767_225_600,
            free: 9,
            cleanup: 8,
            trash: 7,
            partial: false,
        }
        .to_plist();
        // Each field with a wrong plist type discards everything,
        // as upstream's class checks do.
        for broken in [
            good.replace("<integer>8</integer>", "<string>8</string>"),
            good.replace("<integer>9</integer>", "<real>9.0</real>"),
            good.replace("<integer>7</integer>", "<integer>-7</integer>"),
            good.replace(
                "<date>2026-01-01T00:00:00Z</date>",
                "<string>2026-01-01T00:00:00Z</string>",
            ),
            good.replace("<integer>0</integer>", "<string>no</string>"),
            good.replace("<key>trash</key>", "<key>gone</key>"),
            good.replace("2026-01-01", "2026-02-30"),
            String::new(),
            "not a plist".to_string(),
        ] {
            assert_eq!(Summary::from_plist(&broken), None, "{broken}");
        }
    }

    #[test]
    fn plist_dates_convert_both_ways() {
        for (unix, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (86_399, "1970-01-01T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"), // leap day
            (1_767_225_600, "2026-01-01T00:00:00Z"),
            (4_102_444_800, "2100-01-01T00:00:00Z"),
        ] {
            assert_eq!(plist_date(unix), text);
            assert_eq!(parse_plist_date(text), Some(unix));
        }
        assert_eq!(parse_plist_date("2026-01-01T00:00:00+01:00"), None);
        assert_eq!(parse_plist_date("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_plist_date("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn save_is_gated_on_support_dir_existing() {
        let home = temp_home("gated");
        let summary = Summary {
            date: 42,
            free: 100,
            cleanup: 10,
            trash: 4,
            partial: false,
        };
        // No opt-in yet: nothing created, reported as skipped.
        assert_eq!(
            save_summary(&home, &summary).expect("gated save"),
            SaveOutcome::Skipped
        );
        assert!(!support_dir(&home).expect("dir").exists());
        assert_eq!(load_summary(&home), None);

        // Opt in, then save/load/clear round-trip.
        prepare_support_dir(&home).expect("prepare");
        assert_eq!(
            save_summary(&home, &summary).expect("save"),
            SaveOutcome::Saved
        );
        assert_eq!(load_summary(&home), Some(summary));
        // A second save replaces atomically.
        let newer = Summary {
            date: 43,
            ..summary
        };
        save_summary(&home, &newer).expect("resave");
        assert_eq!(load_summary(&home), Some(newer));
        clear_summary(&home);
        assert_eq!(load_summary(&home), None);
        clear_summary(&home); // already gone: still fine

        // Unusable homes never write anywhere.
        assert!(save_summary(Path::new("/"), &summary).is_err());
        assert!(prepare_support_dir(Path::new("relative")).is_err());
        clear_summary(Path::new("/"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn size_text_menu_decimal_boundaries() {
        assert_eq!(size_text_menu(0), "0 B");
        assert_eq!(size_text_menu(1), "<1 MB");
        assert_eq!(size_text_menu(999_999), "<1 MB");
        assert_eq!(size_text_menu(1_000_000), "1 MB");
        assert_eq!(size_text_menu(999_499_999), "999 MB");
        assert_eq!(size_text_menu(1_000_000_000), "1.0 GB");
        assert_eq!(size_text_menu(9_940_000_000), "9.9 GB");
        assert_eq!(size_text_menu(10_000_000_000), "10 GB");
        assert_eq!(size_text_menu(499_600_000_000), "500 GB");
        assert_eq!(size_text_menu(999_999_999_999), "1000 GB");
        assert_eq!(size_text_menu(1_000_000_000_000), "1.00 TB");
        assert_eq!(size_text_menu(2_346_000_000_000), "2.35 TB");
    }

    #[test]
    fn scan_age_boundaries() {
        let now = 10_000_000;
        assert_eq!(scan_age(now, now), "just now");
        assert_eq!(scan_age(now - 59, now), "just now");
        assert_eq!(scan_age(now - 60, now), "1 min ago");
        assert_eq!(scan_age(now - 3599, now), "59 min ago");
        assert_eq!(scan_age(now - 3600, now), "1 h ago");
        assert_eq!(scan_age(now - 86_399, now), "23 h ago");
        assert_eq!(scan_age(now - 86_400, now), "1 d ago");
        assert_eq!(scan_age(now - 30 * 86_400, now), "30 d ago");
        // A clock that moved backwards reads as just now.
        assert_eq!(scan_age(now + 500, now), "just now");
    }

    #[test]
    fn meter_fractions_match_upstream() {
        assert_eq!(meter_fractions(0, 0, 0), (0.0, 0.0));
        assert_eq!(meter_fractions(100, 100, 0), (0.0, 0.0));
        assert_eq!(meter_fractions(100, 0, 0), (1.0, 0.0));
        let (used, cleanup) = meter_fractions(200, 50, 30);
        assert!((used - 0.75).abs() < 1e-12);
        assert!((cleanup - 0.15).abs() < 1e-12);
        // Free above total (reserved-block accounting) is empty.
        assert_eq!(meter_fractions(100, 150, 10).0, 0.0);
        // Cleanup may exceed used; the panel clips with min().
        let (used, cleanup) = meter_fractions(100, 90, 50);
        assert!(cleanup > used);
    }

    #[test]
    fn free_drop_threshold_is_ten_gb() {
        assert!(!free_dropped(20_000_000_000, 10_000_000_001));
        assert!(free_dropped(20_000_000_000, 10_000_000_000));
        assert!(free_dropped(20_000_000_000, 0));
        assert!(!free_dropped(0, 0));
        assert!(!free_dropped(u64::MAX, u64::MAX));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_support_dir_is_refused() {
        let home = temp_home("symlinked-support");
        let summary = Summary {
            date: 42,
            free: 100,
            cleanup: 10,
            trash: 4,
            partial: false,
        };
        // Plant a symlink where the support directory belongs,
        // pointing at a directory the user never opted into.
        let elsewhere = home.join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("elsewhere");
        let dir = support_dir(&home).expect("dir");
        fs::create_dir_all(dir.parent().expect("parent")).expect("parents");
        std::os::unix::fs::symlink(&elsewhere, &dir).expect("plant symlink");

        assert!(prepare_support_dir(&home).is_err());
        assert!(save_summary(&home, &summary).is_err());
        assert_eq!(load_summary(&home), None);
        clear_summary(&home);
        // Nothing was written or deleted through the link.
        assert!(!elsewhere.join(SUMMARY_FILE).exists());

        // A symlinked plist inside a real support directory is not
        // read either, and saving replaces the link itself rather
        // than writing through it.
        fs::remove_file(&dir).expect("remove link");
        prepare_support_dir(&home).expect("prepare real dir");
        let victim = home.join("victim");
        fs::write(&victim, summary.to_plist()).expect("victim");
        std::os::unix::fs::symlink(&victim, dir.join(SUMMARY_FILE)).expect("plant plist link");
        assert_eq!(load_summary(&home), None);
        let newer = Summary {
            date: 43,
            ..summary
        };
        save_summary(&home, &newer).expect("save over link");
        assert_eq!(load_summary(&home), Some(newer));
        assert_eq!(
            fs::read_to_string(&victim).expect("victim intact"),
            summary.to_plist()
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn save_leaves_no_temp_files() {
        let home = temp_home("no-temp-leftovers");
        prepare_support_dir(&home).expect("prepare");
        let summary = Summary {
            date: 42,
            free: 100,
            cleanup: 10,
            trash: 4,
            partial: false,
        };
        save_summary(&home, &summary).expect("save");
        save_summary(&home, &summary).expect("resave");
        let dir = support_dir(&home).expect("dir");
        let names: Vec<String> = fs::read_dir(&dir)
            .expect("read support dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [SUMMARY_FILE]);
        let _ = fs::remove_dir_all(&home);
    }
}
