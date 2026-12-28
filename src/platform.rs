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
//! Hardening rules for every hand-off below: tools are resolved by
//! absolute fixed path, never through `PATH` (a writable `PATH` entry
//! must not be able to substitute `xdg-open`/`gio`/…); paths handed
//! over are absolute, in [`usual_path`] form, and separated from
//! options with `--` where the tool accepts it; `open_path` opens
//! directories only — never a file (which could launch an
//! application) and never a URL ([`open_url`] is the one, validated,
//! URL route). Child output is drained but retained only up to
//! [`MAX_CHILD_OUTPUT`], and blocking children have a timeout after
//! which they are killed.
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
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Duration;

/// Most child stdout/stderr retained in memory. Output past this is
/// drained and discarded, so a chatty or hostile tool cannot grow
/// the process without bound.
pub(crate) const MAX_CHILD_OUTPUT: usize = 64 * 1024;

/// The user's home directory, from `$HOME` (`%USERPROFILE%` on
/// Windows, as upstream `main.blood` reads it). A relative or
/// root-only value is rejected: every consumer joins onto home or
/// scans it, and a relative `HOME` would silently retarget those
/// joins at the working directory.
#[cfg(not(windows))]
pub fn home_dir() -> Option<PathBuf> {
    usable_home(std::env::var_os("HOME"))
}

/// The user's home directory, from `%USERPROFILE%`.
#[cfg(windows)]
pub fn home_dir() -> Option<PathBuf> {
    usable_home(std::env::var_os("USERPROFILE"))
}

/// [`home_dir`] with the environment value spelled out for tests.
fn usable_home(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let home = PathBuf::from(value?);
    let has_name = home
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    (home.is_absolute() && has_name).then_some(home)
}

/// Whether a path carries U+FFFD, which may stand for an invalid
/// UTF-8 byte from a lossy display name — the path could then name
/// a different file than the one shown, so it is never handed to a
/// desktop tool as-is.
fn lossy(path: &Path) -> bool {
    path.to_string_lossy().contains('\u{fffd}')
}

/// Resolve a Linux desktop tool by fixed path only, `/usr/bin`
/// first, then `/bin`, then `/usr/local/bin`. `PATH` is never
/// consulted. `None` when no fixed location holds an executable
/// file; the caller then does nothing rather than spawn a
/// substitute.
#[cfg(target_os = "linux")]
fn linux_tool(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    for dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let candidate = Path::new(dir).join(name);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

/// A Windows system tool under a validated `%SystemRoot%`
/// (`<drive>:\…`); anything else — relative, UNC, drive-relative —
/// falls back to `C:\Windows`. Never a bare name: `explorer.exe`
/// or `powershell.exe` resolved through the working directory or
/// `PATH` is a classic plant-a-binary route.
#[cfg(windows)]
fn windows_tool(relative: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| valid_system_root(root))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join(relative)
}

/// Whether `root` spells `<drive>:\…` (or `<drive>:/…`).
#[cfg(any(windows, test))]
fn valid_system_root(root: &Path) -> bool {
    let text = root.to_string_lossy();
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && root.is_absolute()
}

/// Open a **directory** in the file manager. Fire-and-forget;
/// returns whether the opener process started. Files are refused:
/// handing a file to the desktop handler can launch an application
/// (an `.app`, a script, a document handler), which a disk map's
/// "Open" must never do — callers reveal files instead. URLs are
/// refused too; [`open_url`] is the validated URL route. The path
/// is handed over absolute, in [`usual_path`] form, after `--`.
pub fn open_path(path: &Path) -> bool {
    let dir = usual_path(path);
    if !dir.is_absolute() || lossy(&dir) || !dir.is_dir() {
        return false;
    }
    open_dir(&dir)
}

#[cfg(target_os = "linux")]
fn open_dir(dir: &Path) -> bool {
    match linux_tool("xdg-open") {
        Some(tool) => spawn_detached(&tool, &[OsStr::new("--"), dir.as_os_str()]),
        None => false,
    }
}

#[cfg(target_os = "macos")]
fn open_dir(dir: &Path) -> bool {
    // `-a Finder`, not the default handler: even for a directory,
    // LaunchServices could route a bundle-shaped folder to an app.
    spawn_detached(
        Path::new("/usr/bin/open"),
        &[
            OsStr::new("-a"),
            OsStr::new("Finder"),
            OsStr::new("--"),
            dir.as_os_str(),
        ],
    )
}

#[cfg(windows)]
fn open_dir(dir: &Path) -> bool {
    // Explorer takes no `--`; the absolute drive path cannot be
    // mistaken for one of its `/` switches. (Explorer's exit code
    // is famously meaningless, so only the spawn is judged.)
    spawn_detached(&windows_tool("explorer.exe"), &[dir.as_os_str()])
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn open_dir(_dir: &Path) -> bool {
    false
}

/// Whether `url` may be handed to the desktop browser: an
/// `https://github.com/` URL and nothing else — no other scheme
/// (`file:`, a custom app scheme), no other host, no userinfo, no
/// whitespace/control/backslash smuggling, bounded length. The
/// update panel's release link is the only intended input.
pub fn valid_github_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://github.com/") else {
        return false;
    };
    !rest.is_empty()
        && url.len() <= 2048
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~/%#?=&+,:@".contains(c))
        && !rest.starts_with('/')
        && !rest.contains("..")
}

/// Open a validated GitHub URL in the default browser.
/// Fire-and-forget; returns whether the opener started. Anything
/// [`valid_github_url`] refuses is not spawned at all.
pub fn open_url(url: &str) -> bool {
    if !valid_github_url(url) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        match linux_tool("xdg-open") {
            Some(tool) => spawn_detached(&tool, &[OsStr::new("--"), OsStr::new(url)]),
            None => false,
        }
    }
    #[cfg(target_os = "macos")]
    {
        spawn_detached(
            Path::new("/usr/bin/open"),
            &[OsStr::new("--"), OsStr::new(url)],
        )
    }
    #[cfg(windows)]
    {
        spawn_detached(&windows_tool("explorer.exe"), &[OsStr::new(url)])
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        false
    }
}

/// Show a path selected in the file manager. Returns whether a file
/// manager was started. May block for the `gdbus` timeout (3s).
/// The path is handed over absolute and in [`usual_path`] form.
/// A lossy (U+FFFD) parent bails outright — opening it could open
/// a different folder than the one shown; a lossy final component
/// falls back to opening the (clean) parent directory.
pub fn reveal_path(path: &Path) -> bool {
    let path = usual_path(path);
    if !path.is_absolute() || lossy(&reveal_parent(&path)) {
        return false;
    }
    if lossy(&path) {
        return open_path(&reveal_parent(&path));
    }
    reveal_clean(&path)
}

/// [`reveal_path`] for an absolute, loss-free path.
#[cfg(target_os = "linux")]
fn reveal_clean(path: &Path) -> bool {
    // Upstream `linux_reveal`: ask FileManager1 to show the item,
    // and if that fails open the parent directory instead — never
    // the item itself, which could launch an application.
    if let Some(gdbus) = linux_tool("gdbus") {
        let items = reveal_items(path);
        let mut command = Command::new(&gdbus);
        command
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
            .stdin(Stdio::null());
        if let Ok(output) = run_capped(&mut command, Duration::from_secs(10))
            && output.status.success()
        {
            return true;
        }
    }
    // The file manager may not implement FileManager1. Open the
    // parent directory (with a trailing slash, as upstream).
    let parent = reveal_parent(path);
    let mut dir = parent.into_os_string();
    if dir != "/" {
        dir.push("/");
    }
    match linux_tool("xdg-open") {
        Some(tool) => spawn_detached(&tool, &[OsStr::new("--"), dir.as_os_str()]),
        None => false,
    }
}

/// Show a path selected in Finder (`open -R`).
#[cfg(target_os = "macos")]
fn reveal_clean(path: &Path) -> bool {
    spawn_detached(
        Path::new("/usr/bin/open"),
        &[OsStr::new("-R"), OsStr::new("--"), path.as_os_str()],
    )
}

/// Show a path selected in Explorer, upstream's invocation:
/// `explorer.exe /select, <path>` with `/select,` and the path as
/// separate arguments. No `--` exists here; the absolute drive
/// path cannot read as a switch.
#[cfg(windows)]
fn reveal_clean(path: &Path) -> bool {
    spawn_detached(
        &windows_tool("explorer.exe"),
        &[OsStr::new("/select,"), path.as_os_str()],
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn reveal_clean(_path: &Path) -> bool {
    false
}

/// How long a folder picker may stay open before it is killed.
/// Generous — a person is choosing — but bounded, so a wedged
/// picker cannot pin the worker thread forever.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const PICKER_TIMEOUT: Duration = Duration::from_secs(600);

/// Validate what a picker printed before it becomes a scan root:
/// strict UTF-8 (never lossy), no U+FFFD, one trailing newline
/// (plus PowerShell's CR), then an absolute directory that exists
/// and can be listed. Anything else is `None`, as a cancel is.
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn validated_pick(stdout: &[u8], truncated: bool) -> Option<PathBuf> {
    if truncated {
        return None;
    }
    let text = std::str::from_utf8(stdout).ok()?;
    if text.contains('\u{fffd}') {
        return None;
    }
    let picked = picker_path(text);
    let picked = picked.strip_suffix('\r').unwrap_or(picked);
    if picked.is_empty() {
        return None;
    }
    let path = PathBuf::from(picked);
    (path.is_absolute() && path.is_dir() && std::fs::read_dir(&path).is_ok()).then_some(path)
}

/// Ask the user to choose a folder, starting at `start`. BLOCKING: the
/// coordinator calls this on a background thread. Returns `None` on
/// cancel, on picker failure, or where no picker is available. A
/// `start` that is not an absolute directory is not passed on.
#[cfg(target_os = "linux")]
pub fn pick_folder(start: &Path) -> Option<PathBuf> {
    let tool = linux_tool("zenity")?;
    let mut command = Command::new(&tool);
    command
        .arg("--file-selection")
        .arg("--directory")
        .arg("--title=Choose a folder to scan");
    let start = usual_path(start);
    if start.is_absolute() && start.is_dir() && !lossy(&start) {
        let mut filename = std::ffi::OsString::from("--filename=");
        filename.push(start.as_os_str());
        if !start.as_os_str().to_string_lossy().ends_with('/') {
            filename.push("/");
        }
        command.arg(filename);
    }
    command.stdin(Stdio::null());
    let output = run_capped(&mut command, PICKER_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    validated_pick(&output.stdout, output.truncated)
}

/// Ask the user to choose a folder. BLOCKING: the coordinator calls this
/// on a background thread. Returns `None` on cancel or picker failure.
/// `start` is ignored: `choose folder` has no trivially safe way to take
/// a starting path without scripting string escaping.
#[cfg(target_os = "macos")]
pub fn pick_folder(_start: &Path) -> Option<PathBuf> {
    let mut command = Command::new("/usr/bin/osascript");
    command
        .arg("-e")
        .arg("POSIX path of (choose folder)")
        .stdin(Stdio::null());
    let output = run_capped(&mut command, PICKER_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    validated_pick(&output.stdout, output.truncated)
}

/// Ask the user to choose a folder. BLOCKING: the coordinator calls
/// this on a background thread. Returns `None` on cancel or picker
/// failure.
///
/// Upstream opens the native `IFileOpenDialog` through its platform
/// skin; std-only Rust has no COM route here, so this drives the
/// in-box Windows PowerShell (by absolute System32 path) and its
/// `FolderBrowserDialog` instead. The start path travels in an
/// environment variable the script reads — it is never
/// interpolated into script text, so no quoting or injection
/// question arises. A `start` that is not an absolute directory
/// leaves `SelectedPath` unset, which opens at the dialog's
/// default root (the closest this dialog gets to upstream's
/// empty-start "This PC" semantics; the native dialog's exact
/// root is not reproduced).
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
    let powershell = windows_tool(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let start = usual_path(start);
    let start = if start.is_absolute() && start.is_dir() && !lossy(&start) {
        start
    } else {
        PathBuf::new()
    };
    let mut command = Command::new(&powershell);
    command
        .args(["-NoProfile", "-STA", "-Command", SCRIPT])
        .env("LEECH_PICK_START", start.as_os_str())
        .stdin(Stdio::null());
    let output = run_capped(&mut command, PICKER_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    validated_pick(&output.stdout, output.truncated)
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

/// Start a desktop tool (by absolute path) with all streams
/// closed and do not wait for it. A short-lived thread reaps the
/// child so it does not linger as a zombie in a long-running GUI.
/// Returns whether it started.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn spawn_detached(program: &Path, args: &[&OsStr]) -> bool {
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

/// A finished child's status and capped output.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct CappedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    /// Retained for the Trash tool's failure note; only the
    /// Linux/macOS Trash backend reads it. The stream is drained
    /// on Windows too (a full pipe must not block the child),
    /// but nothing there keeps the bytes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stderr: Vec<u8>,
    /// Either stream produced more than [`MAX_CHILD_OUTPUT`]; the
    /// retained bytes are its first [`MAX_CHILD_OUTPUT`].
    truncated: bool,
}

/// Run a child to completion with stdout/stderr drained but
/// retained only up to [`MAX_CHILD_OUTPUT`] each, killing it when
/// `timeout` passes. Draining continues past the cap so the child
/// never blocks on a full pipe; retention is what is bounded.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run_capped(command: &mut Command, timeout: Duration) -> std::io::Result<CappedOutput> {
    use std::io::Read;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    fn drain<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut truncated = false;
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = MAX_CHILD_OUTPUT.saturating_sub(kept.len());
                        if room > 0 {
                            kept.extend_from_slice(&buf[..n.min(room)]);
                        }
                        if n > room {
                            truncated = true;
                        }
                    }
                }
            }
            (kept, truncated)
        })
    }
    let stdout_thread = child.stdout.take().map(drain);
    let stderr_thread = child.stderr.take().map(drain);
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                break child.wait()?;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let (stdout, out_truncated) = stdout_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    let (stderr, err_truncated) = stderr_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    // Drained but not retained off Linux/macOS (see the field).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _stderr = stderr;
    Ok(CappedOutput {
        status,
        stdout,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        stderr,
        truncated: out_truncated || err_truncated,
    })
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
    fn home_must_be_absolute_with_a_name() {
        assert_eq!(usable_home(None), None);
        assert_eq!(usable_home(Some("".into())), None);
        assert_eq!(usable_home(Some("relative/home".into())), None);
        assert_eq!(usable_home(Some(".".into())), None);
        #[cfg(not(windows))]
        {
            assert_eq!(usable_home(Some("/".into())), None);
            assert_eq!(
                usable_home(Some("/home/me".into())),
                Some(PathBuf::from("/home/me"))
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(usable_home(Some(r"C:\".into())), None);
            assert_eq!(usable_home(Some(r"\Users\me".into())), None);
            assert_eq!(
                usable_home(Some(r"C:\Users\me".into())),
                Some(PathBuf::from(r"C:\Users\me"))
            );
        }
    }

    #[test]
    fn github_url_validation_is_exact() {
        assert!(valid_github_url(
            "https://github.com/dqbq/leech-rs/releases/tag/v0.4.0"
        ));
        for bad in [
            "http://github.com/dqbq/leech-rs",
            "https://github.com.evil.example/dqbq",
            "https://github.com@evil.example/dqbq",
            "https://github.com",
            "https://github.com/",
            "https://github.com//evil.example",
            "file:///etc/passwd",
            "https://github.com/dqbq/leech-rs\n--evil",
            "https://github.com/dqbq/../etc",
            "javascript:alert(1)",
            "",
        ] {
            assert!(!valid_github_url(bad), "{bad}");
        }
    }

    #[test]
    fn system_root_must_be_a_drive_path() {
        #[cfg(windows)]
        {
            assert!(valid_system_root(Path::new(r"C:\Windows")));
            assert!(!valid_system_root(Path::new(r"Windows")));
            assert!(!valid_system_root(Path::new(r"\server\share")));
            assert!(!valid_system_root(Path::new(r"C:Windows")));
        }
        // Off Windows a drive spelling is just a relative path.
        #[cfg(not(windows))]
        assert!(!valid_system_root(Path::new(r"C:\Windows")));
    }

    #[test]
    fn validated_pick_requires_a_real_readable_directory() {
        let dir = std::env::temp_dir().join(format!("leech-rs-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let line = format!("{}\n", dir.display());
        assert_eq!(validated_pick(line.as_bytes(), false), Some(dir.clone()));
        // Truncated, lossy, non-UTF-8, relative, missing, and file
        // picks are all refused.
        assert_eq!(validated_pick(line.as_bytes(), true), None);
        assert_eq!(validated_pick("/tmp/\u{fffd}\n".as_bytes(), false), None);
        assert_eq!(validated_pick(b"/tmp/\xff\n", false), None);
        assert_eq!(validated_pick(b"relative/dir\n", false), None);
        assert_eq!(validated_pick(b"/no/such/dir\n", false), None);
        let file = dir.join("a-file");
        std::fs::write(&file, b"x").expect("file");
        let line = format!("{}\n", file.display());
        assert_eq!(validated_pick(line.as_bytes(), false), None);
        let _ = std::fs::remove_dir_all(&dir);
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
// argument after `--`; no shell is involved. Callers validate the
// path first (`crate::engine::trash::revalidate`); this backend
// additionally refuses anything not absolute and loss-free, in
// [`usual_path`] form, on every platform.

/// Moves paths to the system Trash: `gio trash` on Linux,
/// `/usr/bin/trash` on macOS. Blocking while the tool runs; call it
/// off the UI thread, as upstream's desktop worker does.
pub struct SystemTrash;

impl crate::engine::trash::TrashBackend for SystemTrash {
    fn trash(&self, path: &Path) -> Result<(), String> {
        let path = usual_path(path);
        if !trash_path_is_safe(&path) {
            return Err("Cannot safely move this path to Trash".to_string());
        }
        system_trash(&path)
    }
}

/// Linux, upstream `trash_path`: `gio trash -- <path>`, with `gio`
/// resolved by fixed path only.
#[cfg(target_os = "linux")]
fn system_trash(path: &Path) -> Result<(), String> {
    let gio = linux_tool("gio").ok_or_else(|| "gio did not start".to_string())?;
    run_trash_tool(
        &gio,
        &[OsStr::new("trash"), OsStr::new("--"), path.as_os_str()],
    )
}

/// macOS, upstream `trash_path`: `/usr/bin/trash -- <path>`.
#[cfg(target_os = "macos")]
fn system_trash(path: &Path) -> Result<(), String> {
    run_trash_tool(
        Path::new("/usr/bin/trash"),
        &[OsStr::new("--"), path.as_os_str()],
    )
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

/// Whether a path may be handed to a Trash tool: absolute, and
/// free of U+FFFD (a replacement character may stand for an
/// invalid UTF-8 byte in a display name, so the path could name a
/// different file).
fn trash_path_is_safe(path: &Path) -> bool {
    path.is_absolute() && !lossy(path)
}

/// Longest Trash failure note surfaced to the UI.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const MAX_TRASH_NOTE: usize = 512;

/// A Trash tool's stderr as a UI note: trimmed, control
/// characters (terminal escapes included) flattened to spaces,
/// truncated to [`MAX_TRASH_NOTE`] characters with an ellipsis.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn trash_note(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut note: String = text
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if note.chars().count() > MAX_TRASH_NOTE {
        note = note.chars().take(MAX_TRASH_NOTE).collect();
        note.push('\u{2026}');
    }
    note.trim().to_string()
}

/// Run a Trash tool (by absolute path) with an argument vector
/// and report what went wrong, or nothing. Upstream `run_tool`:
/// success is silence, a failure is the tool's trimmed stderr
/// (capped and truncated, see [`trash_note`]; or "`<program>`
/// failed" when it printed nothing), and a tool that cannot
/// start is "`<program>` did not start". Output retention is
/// capped at [`MAX_CHILD_OUTPUT`] and the tool is killed after
/// two minutes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_trash_tool(program: &Path, args: &[&OsStr]) -> Result<(), String> {
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null());
    match run_capped(&mut command, Duration::from_secs(120)) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let problem = trash_note(&output.stderr);
            if problem.is_empty() {
                Err(format!("{name} failed"))
            } else {
                Err(problem)
            }
        }
        Err(_) => Err(format!("{name} did not start")),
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

    #[test]
    fn trash_note_is_capped_and_control_free() {
        assert_eq!(trash_note(b"  gio: failed\n"), "gio: failed");
        assert_eq!(trash_note(b"\x1b[31mred\x07"), "[31mred");
        let long = vec![b'x'; MAX_CHILD_OUTPUT];
        let note = trash_note(&long);
        assert_eq!(note.chars().count(), MAX_TRASH_NOTE + 1);
        assert!(note.ends_with('\u{2026}'));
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
#[cfg_attr(windows, allow(dead_code))]
pub fn usual_path_on(path: &Path, macos: bool, exists: impl Fn(&Path) -> bool) -> PathBuf {
    if !macos {
        return path.to_path_buf();
    }
    let data = Path::new(crate::engine::menu_summary::DATA_VOLUME);
    if let Ok(rest) = path.strip_prefix(data)
        && !rest.as_os_str().is_empty()
    {
        let short = Path::new("/").join(rest);
        if exists(&short) {
            return short;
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

/// Lexically collapse `.`/`..` without touching the filesystem,
/// so a relative symlink target can be compared with the absolute
/// bundle path it names.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(std::path::Component::Normal(_))
                ) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The absolute path a symlink at `dest` points at: a relative
/// target is resolved against `dest`'s directory, lexically.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn resolved_link_target(dest: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        normalize_lexical(target)
    } else {
        let base = dest.parent().unwrap_or_else(|| Path::new("/"));
        normalize_lexical(&base.join(target))
    }
}

/// Whether a (resolved, absolute) symlink target is one of ours.
/// Ownership is exact: the bundle we would link now, or an
/// existing `Leech.app` under a leech-named install prefix that
/// still holds our executable (`Contents/MacOS/leech-rs` — the
/// upstream `Leech` executable does not count). A **dangling**
/// target that is not exactly the expected bundle is foreign and
/// never touched: after an uninstall we cannot prove a dangling
/// link was ours, and deleting someone else's link on a guess is
/// worse than leaving ours behind. A symlink to some other
/// `Leech.app` — upstream's, say, in `/Applications` — is foreign.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_our_link_target(target: &Path, expected: Option<&Path>) -> bool {
    if expected.is_some_and(|bundle| normalize_lexical(bundle) == target) {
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
    under_leech_prefix && target.join("Contents/MacOS/leech-rs").is_file()
}

/// Create `dir` if needed and refuse it if it is a symlink: the
/// directories we write links/plists into (`~/Applications`,
/// `~/Library/LaunchAgents`) must be the real ones, not a
/// redirect planted to aim the write elsewhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn ensure_real_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("leech: cannot create {}: {error}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|error| format!("leech: cannot inspect {}: {error}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "leech: {} is not a real directory, leaving it alone",
            dir.display()
        ));
    }
    Ok(())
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
/// no-op, and our own older (still existing) link is repointed.
/// A dangling foreign link is refused, never replaced.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn link_app(home: &Path, exe: &Path) -> Result<LinkOutcome, String> {
    if !crate::engine::menu_summary::valid_home(home) {
        return Err("leech: HOME is not a usable home directory".to_string());
    }
    let bundle = resolve_app_bundle(exe, |path| path.is_dir())
        .ok_or_else(|| "leech: could not find Leech.app beside this executable".to_string())?;
    let dest = app_link_path(home);
    // Running through the link itself: already linked by
    // definition, whatever the target spelling.
    if bundle == dest {
        return Ok(LinkOutcome::AlreadyLinked);
    }
    ensure_real_dir(&home.join("Applications"))?;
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
            let resolved = resolved_link_target(&dest, &target);
            if resolved == normalize_lexical(&bundle) {
                Ok(LinkOutcome::AlreadyLinked)
            } else if is_our_link_target(&resolved, Some(&bundle)) {
                std::fs::remove_file(&dest)
                    .and_then(|()| std::os::unix::fs::symlink(&bundle, &dest))
                    .map_err(|error| format!("leech: cannot update {}: {error}", dest.display()))?;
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
    let resolved = resolved_link_target(&dest, &target);
    // A link pointing at itself through ~/Applications is ours
    // when we are running through it.
    if resolved == normalize_lexical(&dest) || is_our_link_target(&resolved, expected.as_deref()) {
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

/// The `Label` value parsed out of a LaunchAgent plist: the
/// `<string>` following `<key>Label</key>`, XML-unescaped for the
/// five specials. Ownership is this parsed value equalling
/// [`MENU_AGENT_LABEL`] exactly — a foreign file merely
/// mentioning our label in a comment or another key is not ours.
fn plist_label(text: &str) -> Option<String> {
    let after_key = text.split("<key>Label</key>").nth(1)?;
    let after_open = after_key.split("<string>").nth(1)?;
    let raw = after_open.split("</string>").next()?;
    Some(
        raw.trim()
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// Read our LaunchAgent plist if it is really ours: a regular
/// file (never a symlink — following one could read, and later
/// remove/replace, a file elsewhere), at most
/// [`MAX_CHILD_OUTPUT`] bytes, whose parsed label is exactly
/// ours. `Ok(None)` = absent, `Err` = present but foreign or
/// unreadable.
fn read_our_launch_agent(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read;
    let meta = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("leech: cannot inspect {}: {error}", path.display()));
        }
        Ok(meta) => meta,
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "leech: {} is not our LaunchAgent, leaving it alone",
            path.display()
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("leech: cannot read {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CHILD_OUTPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("leech: cannot read {}: {error}", path.display()))?;
    if bytes.len() > MAX_CHILD_OUTPUT {
        return Err(format!(
            "leech: {} is not our LaunchAgent, leaving it alone",
            path.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if plist_label(&text).as_deref() == Some(MENU_AGENT_LABEL) {
        Ok(Some(text))
    } else {
        Err(format!(
            "leech: {} is not our LaunchAgent, leaving it alone",
            path.display()
        ))
    }
}

/// Write `contents` to `path` creating it exclusively
/// (`O_EXCL | O_NOFOLLOW`, mode 0600 on Unix): the write can
/// never follow a symlink planted at `path`, and fails rather
/// than truncating whatever appeared there since the check.
fn write_new_file(path: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_EXCL);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("leech: cannot write {}: {error}", path.display()))?;
    file.write_all(contents.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("leech: cannot write {}: {error}", path.display()))
}

/// Whether start-at-login is on: our LaunchAgent plist (parsed
/// label exactly ours, not a symlink) is in place under `home`.
pub fn start_at_login_enabled(home: &Path) -> bool {
    matches!(read_our_launch_agent(&launch_agent_path(home)), Ok(Some(_)))
}

/// Turn start-at-login on or off by writing or removing the
/// user LaunchAgent plist. Enabling replaces only a plist whose
/// parsed label is ours, via remove + exclusive no-follow
/// create; a foreign file or symlink at our path is an error
/// and stays put. `exe` must be absolute — a relative program
/// path in a LaunchAgent resolves against launchd's cwd, not
/// ours. Note this writes the file launchd reads at next login;
/// it does not `launchctl bootstrap` the current session (the
/// running panel is already the current session).
pub fn set_start_at_login(home: &Path, exe: &Path, enabled: bool) -> Result<(), String> {
    if !crate::engine::menu_summary::valid_home(home) {
        return Err("leech: HOME is not a usable home directory".to_string());
    }
    let path = launch_agent_path(home);
    if enabled {
        if !exe.is_absolute() || lossy(exe) {
            return Err("leech: cannot find this executable".to_string());
        }
        let dir = path.parent().expect("launch agent path has a parent");
        ensure_real_dir(dir)?;
        if read_our_launch_agent(&path)?.is_some() {
            std::fs::remove_file(&path)
                .map_err(|error| format!("leech: cannot remove {}: {error}", path.display()))?;
        }
        write_new_file(&path, &launch_agent_plist(exe))
    } else {
        match read_our_launch_agent(&path)? {
            None => Ok(()),
            Some(_) => std::fs::remove_file(&path)
                .map_err(|error| format!("leech: cannot remove {}: {error}", path.display())),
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
            usual_path_on(Path::new("/System/Volumes/Data/Users/me"), true, exists),
            PathBuf::from("/Users/me")
        );
        // The usual path does not exist: keep the real one.
        assert_eq!(
            usual_path_on(Path::new("/System/Volumes/Data/Users/ghost"), true, exists),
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
    fn plist_label_is_parsed_not_mentioned() {
        let ours = launch_agent_plist(Path::new("/Applications/Leech.app/Contents/MacOS/leech-rs"));
        assert_eq!(plist_label(&ours).as_deref(), Some(MENU_AGENT_LABEL));
        // Merely mentioning the label is not ownership.
        let mention = format!("<!-- {MENU_AGENT_LABEL} --><plist><dict></dict></plist>");
        assert_eq!(plist_label(&mention), None);
        let foreign = ours.replace(MENU_AGENT_LABEL, "com.example.other");
        assert_eq!(plist_label(&foreign).as_deref(), Some("com.example.other"));
    }

    #[test]
    fn launch_agent_plist_names_exe_and_label() {
        let plist =
            launch_agent_plist(Path::new("/Applications/Leech.app/Contents/MacOS/leech-rs"));
        assert!(plist.contains("<string>com.github.turjaun985123.leech-rs.menu</string>"));
        assert!(plist.contains("<string>/Applications/Leech.app/Contents/MacOS/leech-rs</string>"));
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
        let dir =
            std::env::temp_dir().join(format!("leech-rs-app-link-{}-{tag}", std::process::id()));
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
    fn dangling_foreign_link_is_refused_old_bundle_repointed() {
        let home = temp_home("stale");
        let exe = fake_install(&home);
        let dest = app_link_path(&home);
        std::fs::create_dir_all(home.join("Applications")).expect("Applications");
        // A dangling link under a leech-named prefix: ownership
        // cannot be proven, so it is foreign and stays put.
        let stale = home.join("prefix/Cellar/leech-rs/0.1.0/Leech.app");
        std::os::unix::fs::symlink(&stale, &dest).expect("stale link");
        assert!(link_app(&home, &exe).is_err());
        assert_eq!(std::fs::read_link(&dest).expect("link"), stale);
        assert!(unlink_app(&home, None).is_err());
        assert_eq!(std::fs::read_link(&dest).expect("link"), stale);
        std::fs::remove_file(&dest).expect("clear");

        // An older bundle that still exists and holds our
        // executable is ours: repointed on link, removable.
        let old_macos = home.join("prefix/Cellar/leech-rs/0.1.0/Leech.app/Contents/MacOS");
        std::fs::create_dir_all(&old_macos).expect("old bundle");
        std::fs::write(old_macos.join("leech-rs"), b"").expect("old exe");
        let old_bundle = home.join("prefix/Cellar/leech-rs/0.1.0/Leech.app");
        std::os::unix::fs::symlink(&old_bundle, &dest).expect("old link");
        assert_eq!(link_app(&home, &exe), Ok(LinkOutcome::Updated));
        assert_eq!(
            std::fs::read_link(&dest).expect("link"),
            home.join("prefix/opt/leech-rs/Leech.app")
        );
        std::fs::remove_file(&dest).expect("clear");
        std::os::unix::fs::symlink(&old_bundle, &dest).expect("old link again");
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
        // Mentioning our label in a comment is not ownership.
        std::fs::write(&path, format!("<!-- {MENU_AGENT_LABEL} -->")).expect("mention");
        assert!(!start_at_login_enabled(&home));
        assert!(set_start_at_login(&home, exe, true).is_err());
        assert!(set_start_at_login(&home, exe, false).is_err());
        // A symlink at our path is never followed, read as ours,
        // replaced, or removed.
        std::fs::remove_file(&path).expect("clear mention");
        let elsewhere = home.join("elsewhere.plist");
        std::fs::write(&elsewhere, launch_agent_plist(exe)).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink plist");
        assert!(!start_at_login_enabled(&home));
        assert!(set_start_at_login(&home, exe, true).is_err());
        assert!(set_start_at_login(&home, exe, false).is_err());
        assert!(path.is_symlink());
        assert_eq!(
            std::fs::read_to_string(&elsewhere).expect("kept"),
            launch_agent_plist(exe)
        );
        // A relative exe is refused even with a clean slate.
        std::fs::remove_file(&path).expect("clear symlink");
        assert!(set_start_at_login(&home, Path::new("leech-rs"), true).is_err());
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&home);
    }
}
