//! Desktop actions: open, reveal, pick a folder, find home.
//!
//! Ported from upstream `desktop.blood` / `main.blood`. Everything is
//! std-only process spawning, like upstream: `xdg-open` and the
//! FileManager1 D-Bus interface (via `gdbus`) on Linux, `open` and
//! `osascript` on macOS, `explorer.exe` on Windows (upstream's native
//! folder dialog is replaced by a PowerShell `FolderBrowserDialog`,
//! the std-only route; see [`pick_folder`]). No shell is ever
//! involved, so paths are passed as single arguments and need no
//! quoting; the one script (the picker) takes its start path through
//! an environment variable, never interpolated.
//!
//! `open_path` is fire-and-forget. `reveal_path` on Linux waits for the
//! `gdbus` call (bounded by its `--timeout=3`) before falling back, and
//! `pick_folder` blocks until the user chooses; call both off the UI
//! thread, as upstream's desktop worker does.

use std::borrow::Cow;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::process::{Command, Stdio};

/// The user's home directory, from `$HOME` (`%USERPROFILE%` on
/// Windows, as upstream `main.blood` reads it).
#[cfg(not(windows))]
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The user's home directory, from `%USERPROFILE%`.
#[cfg(windows)]
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Open a path with the desktop's default handler. Fire-and-forget;
/// returns whether the opener process started.
#[cfg(target_os = "linux")]
pub fn open_path(path: &Path) -> bool {
    spawn_detached("xdg-open", &[path.as_os_str()])
}

/// Open a path with the desktop's default handler. Fire-and-forget;
/// returns whether the opener process started.
#[cfg(target_os = "macos")]
pub fn open_path(path: &Path) -> bool {
    spawn_detached("open", &[path.as_os_str()])
}

/// Open a path with the desktop's default handler: `explorer.exe`
/// with the path as its one argument. Fire-and-forget; returns
/// whether Explorer started. (Explorer's own exit code is famously
/// meaningless — it reports failure after succeeding — so only the
/// spawn is judged, as upstream's `run_tool` result is ignored here.)
#[cfg(windows)]
pub fn open_path(path: &Path) -> bool {
    spawn_detached("explorer.exe", &[path.as_os_str()])
}

/// Open a path with the desktop's default handler. Unsupported on this
/// platform, so it always returns false.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn open_path(_path: &Path) -> bool {
    false
}

/// Show a path selected in the file manager. Returns whether a file
/// manager was started. May block for the `gdbus` timeout (3s).
///
/// Upstream `linux_reveal`: ask FileManager1 to show the item, and if
/// that fails open the parent directory instead — never the item itself,
/// which could launch an application.
#[cfg(target_os = "linux")]
pub fn reveal_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    // A U+FFFD may stand for an invalid UTF-8 byte from a lossy display
    // name, so the path could name a different file; upstream does not
    // hand such a path to the file manager either.
    let lossy = matches!(path.to_str(), Some(text) if text.contains('\u{fffd}'));
    if !lossy {
        let items = reveal_items(path);
        let status = Command::new("gdbus")
            .arg("call")
            .arg("--session")
            .arg("--timeout=3")
            .arg("--dest")
            .arg("org.freedesktop.FileManager1")
            .arg("--object-path")
            .arg("/org/freedesktop/FileManager1")
            .arg("--method")
            .arg("org.freedesktop.FileManager1.ShowItems")
            .arg(items.as_str())
            .arg("''")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(status, Ok(status) if status.success()) {
            return true;
        }
    }
    // The file manager may not implement FileManager1. Open the parent
    // directory (with a trailing slash, as upstream) instead.
    let parent = reveal_parent(path);
    let mut dir = parent.into_os_string();
    if dir != "/" {
        dir.push("/");
    }
    spawn_detached("xdg-open", &[dir.as_os_str()])
}

/// Show a path selected in Finder (`open -R`). Returns whether `open`
/// started.
#[cfg(target_os = "macos")]
pub fn reveal_path(path: &Path) -> bool {
    spawn_detached("open", &[OsStr::new("-R"), path.as_os_str()])
}

/// Show a path selected in Explorer, upstream's exact invocation:
/// `explorer.exe /select, <path>` with `/select,` and the path as
/// separate arguments. Returns whether Explorer started.
#[cfg(windows)]
pub fn reveal_path(path: &Path) -> bool {
    spawn_detached("explorer.exe", &[OsStr::new("/select,"), path.as_os_str()])
}

/// Show a path selected in the file manager. Unsupported on this
/// platform, so it always returns false.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn reveal_path(_path: &Path) -> bool {
    false
}

/// Ask the user to choose a folder, starting at `start`. BLOCKING: the
/// coordinator calls this on a background thread. Returns `None` on
/// cancel, on picker failure, or where no picker is available.
#[cfg(target_os = "linux")]
pub fn pick_folder(start: &Path) -> Option<PathBuf> {
    let mut filename = std::ffi::OsString::from("--filename=");
    filename.push(start.as_os_str());
    if !start.as_os_str().to_string_lossy().ends_with('/') {
        filename.push("/");
    }
    let output = Command::new("zenity")
        .arg("--file-selection")
        .arg("--directory")
        .arg("--title=Choose a folder to scan")
        .arg(filename)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let picked = picker_path(&text);
    if picked.is_empty() {
        None
    } else {
        Some(PathBuf::from(picked))
    }
}

/// Ask the user to choose a folder. BLOCKING: the coordinator calls this
/// on a background thread. Returns `None` on cancel or picker failure.
/// `start` is ignored: `choose folder` has no trivially safe way to take
/// a starting path without scripting string escaping.
#[cfg(target_os = "macos")]
pub fn pick_folder(_start: &Path) -> Option<PathBuf> {
    let output = Command::new("osascript")
        .arg("-e")
        .arg("POSIX path of (choose folder)")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let picked = picker_path(&text);
    if picked.is_empty() {
        None
    } else {
        Some(PathBuf::from(picked))
    }
}

/// Ask the user to choose a folder. BLOCKING: the coordinator calls
/// this on a background thread. Returns `None` on cancel or picker
/// failure.
///
/// Upstream opens the native `IFileOpenDialog` through its platform
/// skin; std-only Rust has no COM route here, so this drives the
/// in-box Windows PowerShell's `FolderBrowserDialog` instead. The
/// start path travels in an environment variable the script reads —
/// it is never interpolated into script text, so no quoting or
/// injection question arises. An empty or non-directory `start`
/// leaves `SelectedPath` unset, which opens at the dialog's default
/// root (the closest this dialog gets to upstream's empty-start
/// "This PC" semantics; the native dialog's exact root is not
/// reproduced).
#[cfg(windows)]
pub fn pick_folder(start: &Path) -> Option<PathBuf> {
    const SCRIPT: &str = concat!(
        "Add-Type -AssemblyName System.Windows.Forms; ",
        "$dialog = New-Object System.Windows.Forms.FolderBrowserDialog; ",
        "$dialog.Description = 'Choose a folder to scan'; ",
        "$dialog.ShowNewFolderButton = $false; ",
        "if ($env:LEECH_PICK_START -and ",
        "[System.IO.Directory]::Exists($env:LEECH_PICK_START)) ",
        "{ $dialog.SelectedPath = $env:LEECH_PICK_START }; ",
        "if ($dialog.ShowDialog() -eq ",
        "[System.Windows.Forms.DialogResult]::OK) ",
        "{ [Console]::Out.WriteLine($dialog.SelectedPath) } ",
        "else { exit 1 }",
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-Command", SCRIPT])
        .env("LEECH_PICK_START", start.as_os_str())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // PowerShell's WriteLine ends the path with CRLF; `picker_path`
    // removes the LF, the CR is this platform's extra.
    let picked = picker_path(&text);
    let picked = picked.strip_suffix('\r').unwrap_or(picked);
    if picked.is_empty() {
        None
    } else {
        Some(PathBuf::from(picked))
    }
}

/// Ask the user to choose a folder. Unsupported on this platform, so it
/// always returns `None`.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn pick_folder(_start: &Path) -> Option<PathBuf> {
    None
}

/// A `file://` URI for a path, percent-encoding every byte except the
/// unreserved set (`A-Z a-z 0-9 - . _ ~`) and `/`. This is upstream's
/// `push_percent` in Path mode: spaces, `#`, `%`, `?`, apostrophes,
/// backslashes and non-ASCII UTF-8 bytes are all encoded, so the URI
/// cannot be mistaken for shell or URI syntax.
///
/// Only the Linux reveal path calls this; it stays compiled and tested
/// on other platforms, hence the `dead_code` allowance.
#[allow(dead_code)]
pub fn file_uri(path: &Path) -> String {
    let bytes = path_bytes(path);
    let mut uri = String::with_capacity("file://".len() + bytes.len());
    uri.push_str("file://");
    for &byte in bytes.iter() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    Cow::Owned(path.to_string_lossy().into_owned().into_bytes())
}

/// The GVariant argument for FileManager1 `ShowItems`: a single-quoted
/// list holding one file URI. A URI path permits apostrophes; the
/// GVariant single-quoted string does not, so they become `%27`
/// (upstream `reveal_items`; `file_uri` already encodes them, this is
/// belt and braces).
#[cfg(any(target_os = "linux", test))]
fn reveal_items(path: &Path) -> String {
    format!("['{}']", file_uri(path).replace('\'', "%27"))
}

/// The directory a failed reveal falls back to opening: the item's
/// parent, or `/` when it has none. Never the item itself.
#[cfg(any(target_os = "linux", test))]
fn reveal_parent(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// The path a folder picker printed. Zenity and osascript print one
/// trailing newline; remove exactly that one. Do not strip whitespace
/// belonging to the path (upstream `picker_path`).
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
pub(crate) fn picker_path(out: &str) -> &str {
    out.strip_suffix('\n').unwrap_or(out)
}

/// Start a desktop tool with all streams closed and do not wait for it.
/// A short-lived thread reaps the child so it does not linger as a
/// zombie in a long-running GUI. Returns whether it started.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn spawn_detached(program: &str, args: &[&OsStr]) -> bool {
    let spawned = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(child) => {
            let _ = std::thread::spawn(move || {
                let mut child = child;
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_encodes_everything_but_unreserved_and_slash() {
        // The upstream desktop_tests path: space, non-ASCII, #, %, ?,
        // apostrophe and backslash all encode.
        let uri = file_uri(Path::new("/tmp/avec café#%?'\\x"));
        assert_eq!(uri, "file:///tmp/avec%20caf%C3%A9%23%25%3F%27%5Cx");

        let plain = file_uri(Path::new("/a-b_c.d~e/F9"));
        assert_eq!(plain, "file:///a-b_c.d~e/F9");

        let reserved = file_uri(Path::new("/a:b@c+d=e&f"));
        assert_eq!(reserved, "file:///a%3Ab%40c%2Bd%3De%26f");
    }

    #[test]
    fn reveal_items_is_a_single_quoted_gvariant_list() {
        let items = reveal_items(Path::new("/tmp/avec café#%?'\\x"));
        assert_eq!(items, "['file:///tmp/avec%20caf%C3%A9%23%25%3F%27%5Cx']");
    }

    #[test]
    fn picker_path_removes_exactly_one_trailing_newline() {
        assert_eq!(picker_path("/tmp/with space \n"), "/tmp/with space ");
        assert_eq!(
            picker_path("/tmp/ends in newline\n\n"),
            "/tmp/ends in newline\n"
        );
        assert_eq!(picker_path("/tmp/no newline"), "/tmp/no newline");
        assert_eq!(picker_path("\n"), "");
        assert_eq!(picker_path(""), "");
    }

    #[test]
    fn reveal_parent_never_returns_the_item_itself() {
        assert_eq!(reveal_parent(Path::new("/a/b/c.txt")), Path::new("/a/b"));
        assert_eq!(reveal_parent(Path::new("/a")), Path::new("/"));
        assert_eq!(reveal_parent(Path::new("/")), Path::new("/"));
    }
}

// ---------------------------------------------------------------------
// System Trash backend (upstream `trash_path` / `run_tool` in
// `main.blood`). The path is handed to the desktop tool as a single
// argument; no shell is involved. Callers validate the path first
// (`crate::engine::trash::revalidate`); this backend only refuses
// what upstream `trash_path` refuses on Linux.

/// Moves paths to the system Trash: `gio trash` on Linux,
/// `/usr/bin/trash` on macOS. Blocking while the tool runs; call it
/// off the UI thread, as upstream's desktop worker does.
pub struct SystemTrash;

impl crate::engine::trash::TrashBackend for SystemTrash {
    fn trash(&self, path: &Path) -> Result<(), String> {
        system_trash(path)
    }
}

/// Linux, upstream `trash_path`: refuse a relative path or one
/// carrying U+FFFD (a replacement character may stand for an invalid
/// UTF-8 byte in a display name, so the path could name a different
/// file), then `gio trash -- <path>`.
#[cfg(target_os = "linux")]
fn system_trash(path: &Path) -> Result<(), String> {
    if !trash_path_is_safe(path) {
        return Err("Cannot safely move this path to Trash".to_string());
    }
    run_trash_tool(
        "gio",
        &[OsStr::new("trash"), OsStr::new("--"), path.as_os_str()],
    )
}

/// macOS, upstream `trash_path`: `/usr/bin/trash <path>`, with no
/// additional path check, as upstream.
#[cfg(target_os = "macos")]
fn system_trash(path: &Path) -> Result<(), String> {
    run_trash_tool("/usr/bin/trash", &[path.as_os_str()])
}

/// Windows never moves files: upstream's worker answers every Trash
/// job with this instruction instead, and the cleanup UI surfaces it
/// before anything is attempted (see `engine::trash`).
#[cfg(windows)]
fn system_trash(_path: &Path) -> Result<(), String> {
    Err("Use File Explorer to review this folder.".to_string())
}

/// Unsupported elsewhere, as upstream `trash_path`.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn system_trash(_path: &Path) -> Result<(), String> {
    Err("Trash is not supported on this platform".to_string())
}

/// Whether a path may be handed to `gio trash`: absolute, and free of
/// U+FFFD in its lossy text. Compiled on other platforms only for its
/// test, hence the cfg.
#[cfg(any(target_os = "linux", test))]
fn trash_path_is_safe(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().contains('\u{fffd}')
}

/// Run a Trash tool with an argument vector and report what went
/// wrong, or nothing. Upstream `run_tool`: success is silence, a
/// failure is the tool's trimmed stderr (or "`<program>` failed" when
/// it printed nothing), and a tool that cannot start is
/// "`<program>` did not start".
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_trash_tool(program: &str, args: &[&OsStr]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let problem = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if problem.is_empty() {
                Err(format!("{program} failed"))
            } else {
                Err(problem)
            }
        }
        Err(_) => Err(format!("{program} did not start")),
    }
}

#[cfg(test)]
mod system_trash_tests {
    use super::*;

    #[test]
    fn trash_path_is_safe_requires_absolute_without_replacement() {
        // A rooted-but-driveless path is not absolute on Windows.
        #[cfg(windows)]
        let absolute = "C:\\Users\\tester\\proj";
        #[cfg(not(windows))]
        let absolute = "/home/tester/proj";
        assert!(trash_path_is_safe(Path::new(absolute)));
        assert!(!trash_path_is_safe(Path::new("relative/proj")));
        assert!(!trash_path_is_safe(Path::new("")));
        let mut lossy = absolute.to_string();
        lossy.push('\u{fffd}');
        assert!(!trash_path_is_safe(Path::new(&lossy)));
    }
}

// ---------------------------------------------------------------------
// macOS This Mac root mapping (upstream `real_root` / `usual_path`
// in `main.blood`), the `~/Applications/Leech.app` link
// (`--link-app` / `--unlink-app`), and the menu-bar LaunchAgent
// (`packaging/macos/com.github.turjaun985123.leech-rs.menu.plist`).
// The pure decisions take the platform as a parameter so they are
// tested on every CI runner; only the filesystem actions are
// macOS-shaped, and they are written to be harmless elsewhere
// (the flags that call them refuse to run off macOS in `main`).

/// Where the files of `root` really are. On macOS `/` shows the
/// user's files through links into the data volume, so a scan of
/// This Mac walks `/System/Volumes/Data` instead and finds
/// everything outside macOS itself once, under its usual path.
/// The display root stays `/`; this mapping is applied at scan
/// entry points only. Every other root is itself.
pub fn real_root(root: &Path) -> PathBuf {
    real_root_on(root, cfg!(target_os = "macos"))
}

/// [`real_root`] with the platform spelled out for tests.
pub fn real_root_on(root: &Path, macos: bool) -> PathBuf {
    if macos && root == Path::new("/") {
        PathBuf::from(crate::engine::menu_summary::DATA_VOLUME)
    } else {
        root.to_path_buf()
    }
}

/// The path other tools expect for a path found on the data
/// volume: `/System/Volumes/Data/Users/me` is `/Users/me` when
/// that usual path exists (upstream `usual_path`). Clipboard,
/// reveal and Trash hand-offs use this form; scan-internal paths
/// keep the data-volume form. On Windows the usual form is the
/// backslash spelling, as upstream. The UI lane is the caller.
#[allow(dead_code)]
pub fn usual_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        usual_path_on(path, cfg!(target_os = "macos"), |short| short.exists())
    }
}

/// [`usual_path`] with platform and existence spelled out for
/// tests. The data volume root itself is not shortened: upstream
/// requires the `/System/Volumes/Data/` prefix, so the volume
/// keeps its real name.
pub fn usual_path_on(path: &Path, macos: bool, exists: impl Fn(&Path) -> bool) -> PathBuf {
    if !macos {
        return path.to_path_buf();
    }
    let data = Path::new(crate::engine::menu_summary::DATA_VOLUME);
    if let Ok(rest) = path.strip_prefix(data) {
        if !rest.as_os_str().is_empty() {
            let short = Path::new("/").join(rest);
            if exists(&short) {
                return short;
            }
        }
    }
    path.to_path_buf()
}

/// The `Leech.app` bundle a `--link-app` should point at, given
/// the running executable: the bundle the executable already lives
/// in (`…/Leech.app/Contents/MacOS/leech-rs`), else a `Leech.app`
/// beside the executable, else the Homebrew layout
/// `../opt/leech-rs/Leech.app` relative to a `bin/` executable.
/// `exists` judges the beside/opt candidates; the enclosing
/// bundle needs no check, we are running from it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn resolve_app_bundle(exe: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    for ancestor in exe.ancestors().skip(1) {
        if ancestor.extension().is_some_and(|ext| ext == "app") {
            return Some(ancestor.to_path_buf());
        }
    }
    let dir = exe.parent()?;
    let sibling = dir.join("Leech.app");
    if exists(&sibling) {
        return Some(sibling);
    }
    let opt = dir.parent()?.join("opt").join("leech-rs").join("Leech.app");
    if exists(&opt) {
        return Some(opt);
    }
    None
}

/// Whether a symlink target is one of ours: the bundle we would
/// link now, or a `Leech.app` under a leech-named install prefix
/// (an older Homebrew cellar/opt path) that either still holds
/// our executable or dangles after an uninstall. A symlink to
/// some other `Leech.app` — upstream's, say, in `/Applications` —
/// is foreign and never touched.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_our_link_target(target: &Path, expected: Option<&Path>) -> bool {
    if expected.is_some_and(|bundle| bundle == target) {
        return true;
    }
    if target.file_name().is_none_or(|name| name != "Leech.app") {
        return false;
    }
    let under_leech_prefix = target
        .parent()
        .into_iter()
        .flat_map(|parent| parent.components())
        .any(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .to_lowercase()
                .contains("leech")
        });
    if !under_leech_prefix {
        return false;
    }
    !target.exists()
        || target.join("Contents/MacOS/leech-rs").exists()
        || target.join("Contents/MacOS/Leech").exists()
}

/// What [`link_app`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum LinkOutcome {
    /// The link was created.
    Linked,
    /// Our link already pointed at this bundle; nothing changed.
    AlreadyLinked,
    /// Our link pointed at an older bundle and now follows this
    /// one (the upgrade path).
    Updated,
}

/// `~/Applications/Leech.app` under `home`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn app_link_path(home: &Path) -> PathBuf {
    home.join("Applications").join("Leech.app")
}

/// Create the `~/Applications/Leech.app` symlink to the bundle
/// `exe` belongs to, so Leech opens from Applications, Raycast
/// and Spotlight and the link follows upgrades. Never replaces
/// an existing real app or a foreign symlink; re-running is a
/// no-op, and our own stale link is repointed.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn link_app(home: &Path, exe: &Path) -> Result<LinkOutcome, String> {
    if !crate::engine::menu_summary::valid_home(home) {
        return Err("leech: HOME is not a usable home directory".to_string());
    }
    let bundle = resolve_app_bundle(exe, |path| path.is_dir()).ok_or_else(|| {
        "leech: could not find Leech.app beside this executable".to_string()
    })?;
    let dest = app_link_path(home);
    // Running through the link itself: already linked by
    // definition, whatever the target spelling.
    if bundle == dest {
        return Ok(LinkOutcome::AlreadyLinked);
    }
    let applications = home.join("Applications");
    std::fs::create_dir_all(&applications)
        .map_err(|error| format!("leech: cannot create {}: {error}", applications.display()))?;
    match std::fs::symlink_metadata(&dest) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&bundle, &dest)
                .map_err(|error| format!("leech: cannot link {}: {error}", dest.display()))?;
            Ok(LinkOutcome::Linked)
        }
        Err(error) => Err(format!("leech: cannot inspect {}: {error}", dest.display())),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = std::fs::read_link(&dest)
                .map_err(|error| format!("leech: cannot read {}: {error}", dest.display()))?;
            if target == bundle {
                Ok(LinkOutcome::AlreadyLinked)
            } else if is_our_link_target(&target, Some(&bundle)) {
                std::fs::remove_file(&dest)
                    .and_then(|()| std::os::unix::fs::symlink(&bundle, &dest))
                    .map_err(|error| {
                        format!("leech: cannot update {}: {error}", dest.display())
                    })?;
                Ok(LinkOutcome::Updated)
            } else {
                Err(format!(
                    "leech: {} already links to {}, leaving it alone",
                    dest.display(),
                    target.display()
                ))
            }
        }
        Ok(_) => Err(format!(
            "leech: {} already exists and is not a link, leaving it alone",
            dest.display()
        )),
    }
}

/// [`link_app`] off Unix: there is no `~/Applications` symlink
/// convention to make, and `main` refuses the flag before here.
#[cfg(not(unix))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn link_app(_home: &Path, _exe: &Path) -> Result<LinkOutcome, String> {
    Err("leech: --link-app is macOS only".to_string())
}

/// What [`unlink_app`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum UnlinkOutcome {
    /// Our link was removed.
    Unlinked,
    /// There was no link; already the desired state.
    Absent,
}

/// Remove the `~/Applications/Leech.app` link, but only when it
/// is ours (see [`is_our_link_target`]; `exe` names the bundle we
/// would link now, when it can be resolved). Absent is success;
/// a real app or foreign symlink is an error and stays put.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn unlink_app(home: &Path, exe: Option<&Path>) -> Result<UnlinkOutcome, String> {
    if !crate::engine::menu_summary::valid_home(home) {
        return Err("leech: HOME is not a usable home directory".to_string());
    }
    let dest = app_link_path(home);
    let metadata = match std::fs::symlink_metadata(&dest) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(UnlinkOutcome::Absent);
        }
        Err(error) => {
            return Err(format!("leech: cannot inspect {}: {error}", dest.display()));
        }
        Ok(metadata) => metadata,
    };
    if !metadata.file_type().is_symlink() {
        return Err(format!(
            "leech: {} is not a link, leaving it alone",
            dest.display()
        ));
    }
    let target = std::fs::read_link(&dest)
        .map_err(|error| format!("leech: cannot read {}: {error}", dest.display()))?;
    let expected = exe.and_then(|exe| resolve_app_bundle(exe, |path| path.is_dir()));
    // A link pointing at itself through ~/Applications is ours
    // when we are running through it.
    if target == dest || is_our_link_target(&target, expected.as_deref()) {
        std::fs::remove_file(&dest)
            .map_err(|error| format!("leech: cannot remove {}: {error}", dest.display()))?;
        Ok(UnlinkOutcome::Unlinked)
    } else {
        Err(format!(
            "leech: {} links to {}, which is not ours, leaving it alone",
            dest.display(),
            target.display()
        ))
    }
}

/// [`unlink_app`] off Unix; `main` refuses the flag before here.
#[cfg(not(unix))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn unlink_app(_home: &Path, _exe: Option<&Path>) -> Result<UnlinkOutcome, String> {
    Err("leech: --unlink-app is macOS only".to_string())
}

/// LaunchAgent label for the menu-bar helper; also the plist
/// file name in the bundle (`Contents/Library/LaunchAgents/`)
/// and in `~/Library/LaunchAgents/` when the panel enables
/// start-at-login outside the packaged service.
pub const MENU_AGENT_LABEL: &str = "com.github.turjaun985123.leech-rs.menu";

/// `~/Library/LaunchAgents/<label>.plist` under `home`.
pub fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{MENU_AGENT_LABEL}.plist"))
}

/// The LaunchAgent plist that starts `exe --menu-bar` at login.
/// The bundled copy in `packaging/macos/` uses `BundleProgram`
/// instead (ServiceManagement registers it from inside the app);
/// this user-level copy names the executable directly, which is
/// what the panel writes when start-at-login is toggled there.
pub fn launch_agent_plist(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{MENU_AGENT_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{}</string>\n\
         \t\t<string>--menu-bar</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>LimitLoadToSessionType</key>\n\
         \t<string>Aqua</string>\n\
         </dict>\n\
         </plist>\n",
        xml_escape(&exe.to_string_lossy()),
    )
}

/// Escape the five XML specials for plist string content.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Whether start-at-login is on: our LaunchAgent plist is in
/// place under `home`. Content is checked, not just presence, so
/// a same-named foreign file does not read as ours.
pub fn start_at_login_enabled(home: &Path) -> bool {
    std::fs::read_to_string(launch_agent_path(home))
        .is_ok_and(|text| text.contains(MENU_AGENT_LABEL))
}

/// Turn start-at-login on or off by writing or removing the
/// user LaunchAgent plist. Removal only deletes a plist that
/// carries our label. Note this writes the file launchd reads at
/// next login; it does not `launchctl bootstrap` the current
/// session (the running panel is already the current session).
pub fn set_start_at_login(home: &Path, exe: &Path, enabled: bool) -> Result<(), String> {
    if !crate::engine::menu_summary::valid_home(home) {
        return Err("leech: HOME is not a usable home directory".to_string());
    }
    let path = launch_agent_path(home);
    if enabled {
        let dir = path.parent().expect("launch agent path has a parent");
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("leech: cannot create {}: {error}", dir.display()))?;
        std::fs::write(&path, launch_agent_plist(exe))
            .map_err(|error| format!("leech: cannot write {}: {error}", path.display()))
    } else {
        match std::fs::read_to_string(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("leech: cannot read {}: {error}", path.display())),
            Ok(text) if text.contains(MENU_AGENT_LABEL) => std::fs::remove_file(&path)
                .map_err(|error| format!("leech: cannot remove {}: {error}", path.display())),
            Ok(_) => Err(format!(
                "leech: {} is not our LaunchAgent, leaving it alone",
                path.display()
            )),
        }
    }
}

#[cfg(test)]
mod macos_root_tests {
    use super::*;

    #[test]
    fn real_root_maps_only_macos_slash() {
        assert_eq!(
            real_root_on(Path::new("/"), true),
            PathBuf::from("/System/Volumes/Data")
        );
        assert_eq!(real_root_on(Path::new("/"), false), PathBuf::from("/"));
        assert_eq!(
            real_root_on(Path::new("/Users/me"), true),
            PathBuf::from("/Users/me")
        );
        assert_eq!(
            real_root_on(Path::new("/System/Volumes/Data"), true),
            PathBuf::from("/System/Volumes/Data")
        );
    }

    #[test]
    fn usual_path_shortens_only_existing_usual_paths() {
        let exists = |path: &Path| path == Path::new("/Users/me");
        assert_eq!(
            usual_path_on(
                Path::new("/System/Volumes/Data/Users/me"),
                true,
                exists
            ),
            PathBuf::from("/Users/me")
        );
        // The usual path does not exist: keep the real one.
        assert_eq!(
            usual_path_on(
                Path::new("/System/Volumes/Data/Users/ghost"),
                true,
                exists
            ),
            PathBuf::from("/System/Volumes/Data/Users/ghost")
        );
        // The volume root itself keeps its name.
        assert_eq!(
            usual_path_on(Path::new("/System/Volumes/Data"), true, |_| true),
            PathBuf::from("/System/Volumes/Data")
        );
        // Off macOS nothing is shortened; ordinary paths never are.
        assert_eq!(
            usual_path_on(Path::new("/System/Volumes/Data/Users/me"), false, exists),
            PathBuf::from("/System/Volumes/Data/Users/me")
        );
        assert_eq!(
            usual_path_on(Path::new("/Users/me"), true, exists),
            PathBuf::from("/Users/me")
        );
    }

    #[test]
    fn resolve_app_bundle_prefers_enclosing_then_sibling_then_opt() {
        let never = |_: &Path| false;
        assert_eq!(
            resolve_app_bundle(
                Path::new("/Applications/Leech.app/Contents/MacOS/leech-rs"),
                never
            ),
            Some(PathBuf::from("/Applications/Leech.app"))
        );
        assert_eq!(
            resolve_app_bundle(Path::new("/opt/homebrew/bin/leech-rs"), |path| {
                path == Path::new("/opt/homebrew/bin/Leech.app")
            }),
            Some(PathBuf::from("/opt/homebrew/bin/Leech.app"))
        );
        assert_eq!(
            resolve_app_bundle(Path::new("/opt/homebrew/bin/leech-rs"), |path| {
                path == Path::new("/opt/homebrew/opt/leech-rs/Leech.app")
            }),
            Some(PathBuf::from("/opt/homebrew/opt/leech-rs/Leech.app"))
        );
        assert_eq!(
            resolve_app_bundle(Path::new("/usr/local/bin/leech-rs"), never),
            None
        );
    }

    #[test]
    fn our_link_target_recognition() {
        let bundle = Path::new("/opt/homebrew/opt/leech-rs/Leech.app");
        assert!(is_our_link_target(bundle, Some(bundle)));
        // A foreign Leech.app, e.g. upstream's in /Applications.
        assert!(!is_our_link_target(
            Path::new("/Applications/Leech.app"),
            Some(bundle)
        ));
        assert!(!is_our_link_target(
            Path::new("/Users/me/Elsewhere.app"),
            Some(bundle)
        ));
        assert!(!is_our_link_target(
            Path::new("/opt/homebrew/opt/other/Leech.app"),
            None
        ));
    }

    #[test]
    fn launch_agent_plist_names_exe_and_label() {
        let plist = launch_agent_plist(Path::new(
            "/Applications/Leech.app/Contents/MacOS/leech-rs",
        ));
        assert!(plist.contains("<string>com.github.turjaun985123.leech-rs.menu</string>"));
        assert!(plist.contains(
            "<string>/Applications/Leech.app/Contents/MacOS/leech-rs</string>"
        ));
        assert!(plist.contains("<string>--menu-bar</string>"));
        // Paths with XML specials are escaped, never raw.
        let plist = launch_agent_plist(Path::new("/Users/a&b/<Leech>/leech-rs"));
        assert!(plist.contains("/Users/a&amp;b/&lt;Leech&gt;/leech-rs"));
        assert_eq!(
            launch_agent_path(Path::new("/Users/me")),
            PathBuf::from(
                "/Users/me/Library/LaunchAgents/com.github.turjaun985123.leech-rs.menu.plist"
            )
        );
    }
}

#[cfg(all(test, unix))]
mod app_link_tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leech-rs-app-link-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp home");
        dir
    }

    /// A fake install: `<prefix>/opt/leech-rs/Leech.app/Contents/
    /// MacOS/leech-rs` plus `<prefix>/bin/leech-rs`.
    fn fake_install(home: &Path) -> PathBuf {
        let macos = home.join("prefix/opt/leech-rs/Leech.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("bundle");
        std::fs::write(macos.join("leech-rs"), b"").expect("exe in bundle");
        let bin = home.join("prefix/bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let exe = bin.join("leech-rs");
        std::fs::write(&exe, b"").expect("bin exe");
        exe
    }

    #[test]
    fn link_unlink_round_trip_is_idempotent() {
        let home = temp_home("round-trip");
        let exe = fake_install(&home);
        let bundle = home.join("prefix/opt/leech-rs/Leech.app");
        let dest = app_link_path(&home);

        assert_eq!(link_app(&home, &exe), Ok(LinkOutcome::Linked));
        assert_eq!(std::fs::read_link(&dest).expect("link"), bundle);
        assert_eq!(link_app(&home, &exe), Ok(LinkOutcome::AlreadyLinked));

        assert_eq!(unlink_app(&home, Some(&exe)), Ok(UnlinkOutcome::Unlinked));
        assert!(std::fs::symlink_metadata(&dest).is_err());
        assert_eq!(unlink_app(&home, Some(&exe)), Ok(UnlinkOutcome::Absent));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn link_never_replaces_real_app_or_foreign_link() {
        let home = temp_home("never-replace");
        let exe = fake_install(&home);
        let dest = app_link_path(&home);
        std::fs::create_dir_all(&dest).expect("real app dir");
        assert!(link_app(&home, &exe).is_err());
        assert!(dest.is_dir() && !dest.is_symlink());
        assert!(unlink_app(&home, Some(&exe)).is_err());
        assert!(dest.is_dir());

        std::fs::remove_dir_all(&dest).expect("clear real app");
        let foreign = home.join("Elsewhere.app");
        std::fs::create_dir_all(&foreign).expect("foreign app");
        std::os::unix::fs::symlink(&foreign, &dest).expect("foreign link");
        assert!(link_app(&home, &exe).is_err());
        assert_eq!(std::fs::read_link(&dest).expect("link"), foreign);
        assert!(unlink_app(&home, Some(&exe)).is_err());
        assert_eq!(std::fs::read_link(&dest).expect("link"), foreign);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn stale_our_link_is_repointed_and_removable() {
        let home = temp_home("stale");
        let exe = fake_install(&home);
        let dest = app_link_path(&home);
        std::fs::create_dir_all(home.join("Applications")).expect("Applications");
        // An older cellar path that no longer exists.
        let stale = home.join("prefix/Cellar/leech-rs/0.1.0/Leech.app");
        std::os::unix::fs::symlink(&stale, &dest).expect("stale link");
        assert_eq!(link_app(&home, &exe), Ok(LinkOutcome::Updated));
        assert_eq!(
            std::fs::read_link(&dest).expect("link"),
            home.join("prefix/opt/leech-rs/Leech.app")
        );
        // And a stale link unlinks without a resolvable exe.
        std::fs::remove_file(&dest).expect("clear");
        std::os::unix::fs::symlink(&stale, &dest).expect("stale link again");
        assert_eq!(unlink_app(&home, None), Ok(UnlinkOutcome::Unlinked));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn start_at_login_writes_and_removes_only_ours() {
        let home = temp_home("login");
        let exe = Path::new("/Applications/Leech.app/Contents/MacOS/leech-rs");
        assert!(!start_at_login_enabled(&home));
        set_start_at_login(&home, exe, true).expect("enable");
        assert!(start_at_login_enabled(&home));
        set_start_at_login(&home, exe, false).expect("disable");
        assert!(!start_at_login_enabled(&home));
        set_start_at_login(&home, exe, false).expect("disable again is fine");

        // A foreign plist with our file name is left alone.
        let path = launch_agent_path(&home);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("LaunchAgents");
        std::fs::write(&path, "foreign").expect("foreign plist");
        assert!(!start_at_login_enabled(&home));
        assert!(set_start_at_login(&home, exe, false).is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("kept"), "foreign");

        let _ = std::fs::remove_dir_all(&home);
    }
}
