//! The macOS menu-bar helper panel (`leech --menu-bar`).
//!
//! Upstream this is an `NSStatusItem` + `NSPopover` in
//! `packaging/menu.m`: a drop icon with the free space beside it,
//! and a 346×344 panel with the free-space meter, the cleanup
//! estimate from the last This Mac scan, Scan now / Review in
//! Leech, Start at login and Quit menu bar. GPUI 0.3 has no
//! status-item API this port can verify, so the panel itself is a
//! small GPUI window with the same size, content and actions; the
//! status item, popover anchoring, wake refresh and
//! ServiceManagement login registration are the known gaps (see
//! `docs/PARITY.md` when the coordinator records them). Everything
//! behind the panel is upstream-shaped: the singleton flock, the
//! 60-second refresh, `--menu-scan` as a child process, Review
//! spawning `leech /`, and the summary plist in Application
//! Support (see `engine::menu_summary`).
//!
//! Only macOS runs this (`main` refuses the flag elsewhere); the
//! module still compiles everywhere so CI covers it on all three
//! runners.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Div, ElementId, FontWeight, QuitMode, Render, Stateful, Window,
    WindowBounds, WindowOptions, div, px, rgb, size,
};

use crate::engine::menu_summary::{
    Summary, free_dropped, load_summary, meter_fractions, prepare_support_dir, scan_age,
    size_text_menu,
};
use crate::platform::{home_dir, set_start_at_login, start_at_login_enabled};
use crate::volumes::{Space, space_of};

// Upstream menu.m colours.
const PANEL_BG: u32 = 0x201a1d;
const LABEL_BOLD: u32 = 0xfffafa;
const LABEL: u32 = 0xd4c9cc;
const METER_TRACK: u32 = 0xfff7f2;
const METER_USED: u32 = 0x7a2438; // liquid gradient 0x571328..0x9c354b, flattened
const METER_CLEANUP: u32 = 0xef0730;
const BUTTON_BG: u32 = 0x44373c;
const REVIEW_BG: u32 = 0xbf193b;
const NOTE: u32 = 0xffb39f;
const FREE_LOW: u32 = 0xff929b;
const DOT: u32 = 0xff5366;

/// Panel size, upstream `NSMakeRect(0, 0, 346, 344)`.
const PANEL_W: f32 = 346.0;
const PANEL_H: f32 = 344.0;
/// Content column: 18pt margins each side, as upstream frames it.
const CONTENT_W: f32 = 310.0;

/// Run the menu-bar helper. Exit codes mirror upstream
/// `leech_menu_bar`: 1 when the support directory or lock cannot
/// be prepared, 0 when another helper already holds the lock (a
/// login launch and a click in the app can coincide) and after a
/// normal quit.
pub fn run_menu_bar() -> u8 {
    // `home_dir` already rejects a relative/root-only HOME; the
    // support-dir check below applies the same rule again.
    let Some(home) = home_dir() else {
        return 1;
    };
    if prepare_support_dir(&home).is_err() {
        return 1;
    }
    match acquire_singleton(&home) {
        Singleton::Held => {}
        Singleton::Duplicate => return 0,
        Singleton::Failed => return 1,
    }
    // No relative fallback: the panel spawns this path for scans
    // and writes it into the LaunchAgent plist, both of which
    // must name the real executable absolutely.
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    if !exe.is_absolute() {
        return 1;
    }
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let _ = cx.text_system().add_fonts(crate::fonts::embedded());
            let bounds = Bounds::centered(None, size(px(PANEL_W), px(PANEL_H)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |_window, cx| cx.new(|cx| MenuPanel::new(home.clone(), exe.clone(), cx)),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    0
}

enum Singleton {
    Held,
    Duplicate,
    Failed,
}

/// The upstream singleton: `menu.lock` in the support directory,
/// `O_CREAT | O_RDWR | O_CLOEXEC | O_NOFOLLOW`, mode 0600,
/// `flock(LOCK_EX | LOCK_NB)`. `EWOULDBLOCK` means another helper
/// is already running and this launch is a duplicate, not an
/// error. The lock file is leaked on purpose: the lock must live
/// exactly as long as the process, and the kernel releases it on
/// exit however the process dies.
#[cfg(unix)]
fn acquire_singleton(home: &Path) -> Singleton {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let Some(path) = crate::engine::menu_summary::lock_path(home) else {
        return Singleton::Failed;
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path);
    let file = match file {
        Ok(file) => file,
        Err(_) => return Singleton::Failed,
    };
    // SAFETY: `file` is a live open descriptor for the call; flock
    // only associates the advisory lock with it.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
            Singleton::Duplicate
        } else {
            Singleton::Failed
        };
    }
    std::mem::forget(file);
    Singleton::Held
}

/// Off Unix there is no flock and no menu bar; `main` refuses the
/// flag before reaching here.
#[cfg(not(unix))]
fn acquire_singleton(_home: &Path) -> Singleton {
    Singleton::Failed
}

struct MenuPanel {
    home: PathBuf,
    exe: PathBuf,
    summary: Option<Summary>,
    space: Space,
    /// The `--menu-scan` child while a scan runs; the button
    /// becomes Cancel scan, as upstream.
    scanner: Option<Child>,
    /// The running scan was cancelled from the panel, so its
    /// non-zero exit is not a failure to report.
    scan_cancelled: bool,
    /// The `leech /` child Review opened, so a second click does
    /// not stack windows (upstream activates the running app;
    /// GPUI cannot, so the click is a no-op with a note).
    window_child: Option<Child>,
    login: bool,
    note: Option<String>,
    /// One-second ticks; space and summary refresh every 60,
    /// upstream's timer interval. Child processes are polled
    /// every tick so Scan/Cancel state stays honest.
    ticks: u64,
}

impl MenuPanel {
    fn new(home: PathBuf, exe: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut panel = Self {
            home,
            exe,
            summary: None,
            space: Space::default(),
            scanner: None,
            scan_cancelled: false,
            window_child: None,
            login: false,
            note: None,
            ticks: 0,
        };
        panel.refresh();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    this.ticks += 1;
                    let mut changed = this.poll_children();
                    if this.ticks % 60 == 0 {
                        this.refresh();
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        panel
    }

    /// Re-read free space, the stored summary and the login
    /// state. Opening the panel and the 60s timer call this;
    /// neither ever starts a scan (upstream rule).
    fn refresh(&mut self) {
        self.space = space_of(Path::new("/"));
        self.summary = load_summary(&self.home);
        self.login = start_at_login_enabled(&self.home);
    }

    /// Reap finished children. Returns whether anything changed.
    /// A failed scan leaves upstream's note; a finished one
    /// refreshes the estimate it just stored.
    fn poll_children(&mut self) -> bool {
        let mut changed = false;
        if let Some(scanner) = &mut self.scanner {
            match scanner.try_wait() {
                Ok(Some(status)) => {
                    self.scanner = None;
                    self.refresh();
                    if !status.success() && !self.scan_cancelled {
                        self.note =
                            Some("Scan failed. Check folder access and try again.".to_string());
                    }
                    self.scan_cancelled = false;
                    changed = true;
                }
                Ok(None) => {}
                Err(_) => {
                    self.scanner = None;
                    self.scan_cancelled = false;
                    changed = true;
                }
            }
        }
        if let Some(window) = &mut self.window_child
            && matches!(window.try_wait(), Ok(Some(_)) | Err(_))
        {
            self.window_child = None;
            changed = true;
        }
        changed
    }

    fn spawn_self(&self, argument: &str) -> std::io::Result<Child> {
        Command::new(&self.exe)
            .arg(argument)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }

    /// Scan now / Cancel scan (upstream `scanNow:`).
    fn toggle_scan(&mut self, cx: &mut Context<Self>) {
        if let Some(scanner) = &mut self.scanner {
            let _ = scanner.kill();
            self.scan_cancelled = true;
            self.note = None;
            cx.notify();
            return;
        }
        match self.spawn_self("--menu-scan") {
            Ok(child) => {
                self.scanner = Some(child);
                self.scan_cancelled = false;
                self.note = None;
            }
            Err(error) => {
                self.note = Some(format!("Could not start the scan: {error}"));
            }
        }
        cx.notify();
    }

    /// Review in Leech (upstream `openMap:`): open the This Mac
    /// map. Disabled while scanning, as upstream.
    fn review(&mut self, cx: &mut Context<Self>) {
        if self.scanner.is_some() {
            return;
        }
        if self.window_child.is_some() {
            self.note = Some("Leech is already open.".to_string());
            cx.notify();
            return;
        }
        match self.spawn_self("/") {
            Ok(child) => self.window_child = Some(child),
            Err(error) => {
                self.note = Some(format!("Could not open Leech: {error}"));
            }
        }
        cx.notify();
    }

    /// Start at login: write or remove the user LaunchAgent
    /// plist. Upstream registers the bundled agent through
    /// ServiceManagement; the file this writes is the same agent
    /// by label, effective at next login.
    fn toggle_login(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.login;
        match set_start_at_login(&self.home, &self.exe, enabled) {
            Ok(()) => {
                self.login = enabled;
                self.note = None;
            }
            Err(message) => self.note = Some(message),
        }
        cx.notify();
    }

    /// Quit menu bar (upstream `quit:`): stop the scan, then the
    /// helper. `process::exit` rather than a GPUI quit call this
    /// port has not verified; the flock releases with the process
    /// either way.
    fn quit(&mut self) {
        if let Some(scanner) = &mut self.scanner {
            let _ = scanner.kill();
            let _ = scanner.wait();
        }
        std::process::exit(0);
    }
}

fn label(text: String, size_pt: f32, bold: bool, color: u32) -> Div {
    div()
        .text_size(px(size_pt))
        .font_weight(if bold {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(rgb(color))
        .child(text)
}

/// A fixed-size centred button, upstream bezel colour by default.
fn panel_button(
    id: impl Into<ElementId>,
    text: &str,
    width: f32,
    height: f32,
    bg: u32,
    color: u32,
) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(width))
        .h(px(height))
        .flex()
        .flex_row()
        .items_center()
        .rounded_md()
        .bg(rgb(bg))
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(BUTTON_BG)).text_color(rgb(LABEL_BOLD)))
        .child(div().flex_1())
        .child(label(text.to_string(), 13.0, true, color))
        .child(div().flex_1())
}

/// One content row: 18pt margins around a 310pt column.
fn row(content: Div) -> Div {
    div()
        .flex()
        .flex_row()
        .child(div().w(px(18.0)))
        .child(content.w(px(CONTENT_W)))
        .child(div().w(px(18.0)))
}

impl Render for MenuPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let available = self.space.total > 0;
        let free = self.space.free;
        let summary = self.summary;
        let cleanup = summary.map(|s| s.cleanup).unwrap_or(0);
        let (used_frac, cleanup_frac) = meter_fractions(self.space.total, free, cleanup);
        let scanning = self.scanner.is_some();

        let free_label = if available {
            format!("{} free", size_text_menu(free))
        } else {
            "Space unavailable".to_string()
        };
        let free_color = if available && free < 10_000_000_000 {
            FREE_LOW
        } else {
            LABEL_BOLD
        };
        let total_label = if available {
            format!(
                "{} used of {}",
                size_text_menu(self.space.total - free.min(self.space.total)),
                size_text_menu(self.space.total)
            )
        } else {
            "Try again later".to_string()
        };

        // Meter: white track, burgundy used, bright-red cleanup
        // segment at the right end of the used part (upstream
        // LeechMeter, gradients flattened to solids).
        let used_w = (CONTENT_W as f64 * used_frac) as f32;
        let cleanup_w = (CONTENT_W as f64 * cleanup_frac.min(used_frac)) as f32;
        let meter = div()
            .w(px(CONTENT_W))
            .h(px(12.0))
            .rounded_md()
            .overflow_hidden()
            .bg(rgb(METER_TRACK))
            .flex()
            .flex_row()
            .child(
                div()
                    .w(px((used_w - cleanup_w).max(0.0)))
                    .h(px(12.0))
                    .bg(rgb(METER_USED)),
            )
            .child(div().w(px(cleanup_w)).h(px(12.0)).bg(rgb(METER_CLEANUP)));

        let amount = summary
            .map(|s| size_text_menu(s.cleanup))
            .unwrap_or_else(|| "—".to_string());
        let trash = match summary {
            Some(s) if s.trash > 0 || !s.partial => size_text_menu(s.trash),
            _ => "—".to_string(),
        };
        let age = match summary {
            Some(s) => format!(
                "Scanned {}{}",
                scan_age(s.date, now),
                if s.partial { " · Partial" } else { "" }
            ),
            None => "Scan This Mac for an estimate".to_string(),
        };
        let note = if scanning {
            "Scanning This Mac…".to_string()
        } else if let Some(note) = &self.note {
            note.clone()
        } else if available && summary.is_some_and(|s| free_dropped(s.free, free)) {
            "Free space dropped by 10 GB or more. Rescan?".to_string()
        } else {
            String::new()
        };

        let login = self.login;
        div()
            .w(px(PANEL_W))
            .h(px(PANEL_H))
            .flex()
            .flex_col()
            .bg(rgb(PANEL_BG))
            .child(div().h(px(14.0)))
            .child(row(div()
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .font_family(crate::fonts::SERIF_FAMILY)
                        .text_size(px(22.0))
                        .text_color(rgb(LABEL_BOLD))
                        .child("Leech"),
                )
                .child(div().flex_1())
                .child(label("This Mac".to_string(), 12.0, false, LABEL))))
            .child(div().h(px(16.0)))
            .child(row(label(free_label, 33.0, true, free_color)))
            .child(div().h(px(8.0)))
            .child(row(meter))
            .child(div().h(px(8.0)))
            .child(row(label(total_label, 13.0, false, LABEL)))
            .child(div().h(px(12.0)))
            .child(row(div().h(px(1.0)).bg(rgb(BUTTON_BG))))
            .child(div().h(px(14.0)))
            .child(row(div()
                .flex()
                .flex_row()
                .items_center()
                .child(label("●".to_string(), 13.0, true, DOT))
                .child(div().w(px(6.0)))
                .child(label(
                    "Cleanup estimate".to_string(),
                    15.0,
                    true,
                    LABEL_BOLD,
                ))
                .child(div().flex_1())
                .child(label(amount, 18.0, true, LABEL_BOLD))))
            .child(div().h(px(4.0)))
            .child(row(label(age, 12.0, false, LABEL)))
            .child(div().h(px(12.0)))
            .child(row(div()
                .flex()
                .flex_row()
                .items_center()
                .child(label("Already in Trash".to_string(), 13.0, false, LABEL))
                .child(div().flex_1())
                .child(label(trash, 13.0, false, LABEL))))
            .child(div().h(px(8.0)))
            .child(row(div().h(px(18.0)).child(label(note, 12.0, false, NOTE))))
            .child(div().h(px(6.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .child(div().w(px(16.0)))
                    .child(
                        panel_button(
                            "menu-scan",
                            if scanning { "Cancel scan" } else { "Scan now" },
                            130.0,
                            36.0,
                            BUTTON_BG,
                            LABEL_BOLD,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.toggle_scan(cx);
                            },
                        )),
                    )
                    .child(div().w(px(5.0)))
                    .child(
                        panel_button(
                            "menu-review",
                            "Review in Leech ↗",
                            179.0,
                            36.0,
                            if scanning { BUTTON_BG } else { REVIEW_BG },
                            LABEL_BOLD,
                        )
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.review(cx);
                            },
                        )),
                    )
                    .child(div().w(px(16.0))),
            )
            .child(div().h(px(14.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().w(px(17.0)))
                    .child(
                        div()
                            .id("menu-login")
                            .flex()
                            .flex_row()
                            .items_center()
                            .cursor_pointer()
                            .child(
                                div()
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .rounded_md()
                                    .border_2()
                                    .border_color(rgb(LABEL))
                                    .bg(rgb(if login { REVIEW_BG } else { PANEL_BG }))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .child(div().flex_1())
                                    .child(label(
                                        if login {
                                            "✓".to_string()
                                        } else {
                                            String::new()
                                        },
                                        11.0,
                                        true,
                                        LABEL_BOLD,
                                    ))
                                    .child(div().flex_1()),
                            )
                            .child(div().w(px(6.0)))
                            .child(label("Start at login".to_string(), 13.0, false, LABEL_BOLD))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.toggle_login(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("menu-quit")
                            .cursor_pointer()
                            .child(label("Quit menu bar".to_string(), 12.0, false, LABEL))
                            .on_click(cx.listener(|this, _event, _window, _cx| {
                                this.quit();
                            })),
                    )
                    .child(div().w(px(17.0))),
            )
    }
}
