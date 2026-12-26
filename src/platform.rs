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
