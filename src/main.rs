//! Leech, ported to Rust with GPUI.
//!
//! Usage: `leech-rs [ROOT] [--time]`
//!        `leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]`
//!        `leech-rs --menu-bar | --menu-scan | --link-app |
//!                   --unlink-app` (macOS only, exact single arg)
//! Without arguments it scans This Mac on macOS (root `/`, walked
//! as `/System/Volumes/Data`; see `platform::real_root`), the home
//! directory elsewhere, in a window.
//! `--time` prints scan statistics without opening a window,
//! matching the upstream output shape. `--render` writes BGRA
//! frames to stdout on a 60 fps clock, as upstream does: with no
//! MODE, `flow`, `intro`, or an unknown word it plays the scripted
//! visit (scan tape playback, then the script) over the full-window
//! shot layout at 2x — see `engine::visit` for the exact remaining
//! painter gap. The explicit material words `flat`, `liquid` and
//! `3d` keep the treemap-only painter; liquid and 3D there are CPU
//! approximations of the upstream shader material, not
//! pixel-identical to it; see `engine::render` for the deviations.
//!
//! Windows subsystem decision: this binary deliberately stays a
//! console-subsystem executable. `windows_subsystem = "windows"`
//! plus `AttachConsole` for the CLI modes is doable with std-only
//! FFI, but reattaching stdio after the fact (redirected pipes,
//! `CONOUT$` reopening, Rust's cached stdout handle) is exactly the
//! kind of unverifiable-without-hardware plumbing that breaks
//! `--render` piping silently. The cost of staying console is a
//! console window beside the GUI on Windows; the CLI modes keep
//! working in every shell. Revisit only with a real Windows machine
//! to verify against.

mod engine;
mod fonts;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod menu_bar;
mod platform;
mod ui;
mod volumes;

use std::io::Write;
#[cfg(any(windows, test))]
use std::path::Component;
#[cfg(any(windows, target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::format::{count_text, size_text};
use engine::render::{
    FrameSpec, cell_count_mode, encode_png, parse_render_mode, parse_shot_mode, playback_progress,
    render_at_mode, render_shot_mode,
};
use engine::scan::{Disk, ProgressFn, kinds_in_order, scan, scan_with};
use engine::visit::{VisitPainter, VisitScript, VisitState, parse_visit_script, visit_cell_count};

fn main() -> ExitCode {
    // `args_os`, never `args`: a non-Unicode argument (a folder name
    // in a legacy code page on Windows, invalid UTF-8 on Unix) must
    // be refused with a message, not panic the process. Upstream
    // refuses such paths the same way ("valid Unicode path").
    let mut args: Vec<String> = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(_) => {
                eprintln!("leech: Choose a folder with a valid Unicode path.");
                return ExitCode::FAILURE;
            }
        }
    }
    // macOS helper flags, upstream shape: exact single argument
    // (`main.blood` checks `args.len() == 1` on macOS). With other
    // arguments they are not a mode at all; refuse rather than let
    // the flag fall through to root parsing and open a window.
    if let Some(flag) = args.first().filter(|arg| is_macos_flag(arg)) {
        if args.len() != 1 {
            eprintln!("leech: {flag} takes no other arguments");
            return ExitCode::from(2);
        }
        return run_macos_flag(flag);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: leech-rs [ROOT] [--time]");
        println!("       leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]");
        println!("       leech-rs ROOT --shot OUT.png [flat|3d|review|updates|menu-bar]");
        println!("       leech-rs --menu-bar | --menu-scan | --link-app | --unlink-app");
        println!();
        println!("Scan ROOT (default: This Mac on macOS, your home directory");
        println!("elsewhere) and show what is");
        println!("taking space. --time prints scan statistics, no window.");
        println!("On macOS, --menu-bar runs the menu bar helper, --menu-scan");
        println!("scans This Mac once and stores the menu summary, and");
        println!("--link-app / --unlink-app manage the ~/Applications link.");
        println!("--shot writes a 1440x900 PNG of the full window layout");
        println!("(header, sidebar, marble tiles) without opening a window;");
        println!("--render writes 2880x1800 BGRA frames to stdout between");
        println!("FROM and TO seconds on a 60 fps clock, for piping to");
        println!("ffmpeg. SPEED plays the scan faster than real time,");
        println!("EVERY writes one frame in every N. With no MODE, flow,");
        println!("intro, or an unknown word it plays upstream's scripted");
        println!("visit over the full-window layout; flat, liquid and 3d");
        println!("select the treemap material instead. Liquid and 3d are");
        println!("CPU approximations of the shader material, not");
        println!("pixel-identical to it.");
        return ExitCode::SUCCESS;
    }

    // Upstream shape: ROOT first, then the mode flag (`main.blood`
    // checks args[1]). `--render` anywhere else is not a render, and
    // its numbers are never mistaken for the root.
    let render_args: Option<&[String]> = if args.len() > 1 && args[1] == "--render" {
        Some(&args[2..])
    } else {
        None
    };
    let shot_args: Option<&[String]> = if args.len() > 1 && args[1] == "--shot" {
        Some(&args[2..])
    } else {
        None
    };
    let time_mode =
        render_args.is_none() && shot_args.is_none() && args.iter().any(|a| a == "--time");
    let root_arg = if render_args.is_some() || shot_args.is_some() {
        args.first()
    } else {
        args.iter().find(|a| !a.starts_with("--"))
    };
    let root: PathBuf = match root_arg {
        Some(path) => {
            let path = PathBuf::from(path);
            let joined = if path.is_absolute() {
                path
            } else {
                // Upstream `windows_root` joins against the working
                // directory, falling back to home when there is none.
                let cwd = std::env::current_dir()
                    .ok()
                    .or_else(platform::home_dir)
                    .unwrap_or_else(|| PathBuf::from("/"));
                cwd.join(path)
            };
            // Upstream normalizes the Windows root lexically, so
            // `C:\\Users\\me\\..\\me` scans (and displays) as the
            // folder it names. Unix keeps the path as given.
            #[cfg(windows)]
            let joined = normalize_root(&joined);
            joined
        }
        None => default_root(),
    };

    if !root.exists() {
        eprintln!("leech: {} does not exist", root.display());
        return ExitCode::FAILURE;
    }
    // Upstream: a file root is an error on Windows; on Unix the scan
    // simply comes back denied/empty.
    #[cfg(windows)]
    if !root.is_dir() {
        eprintln!("leech: {} is not a folder", root.display());
        return ExitCode::FAILURE;
    }

    // Scan entry choke point: the display root stays what the
    // user named (`/` for This Mac), the walked root is where
    // the files really are (`/System/Volumes/Data` on macOS).
    // The window receives the display root and applies
    // `platform::real_root` at its own scan entry.
    let scan_root = platform::real_root(&root);
    if let Some(render_args) = render_args {
        return render_scan(&scan_root, render_args);
    }
    if let Some(shot_args) = shot_args {
        return shot_scan(&scan_root, shot_args);
    }
    if time_mode {
        return time_scan(&scan_root);
    }

    ui::run(root);
    ExitCode::SUCCESS
}

/// The folder scanned with no argument. On macOS that is This
/// Mac: `/`, displayed as `/` and walked as the data volume
/// (upstream `main.blood`: no argument means `"/"` there, home
/// is never the default). On Windows `%USERPROFILE%` when it is
/// a real folder, falling back to the system drive root
/// (`%SystemDrive%`, upstream `windows_start`) when the profile
/// is missing; on Linux `$HOME`, falling back to `/`.
fn default_root() -> PathBuf {
    if let Some(root) = no_arg_root(
        cfg!(target_os = "macos"),
        platform::home_dir().filter(|home| home.is_dir()),
    ) {
        return root;
    }
    #[cfg(windows)]
    {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let drive = drive.trim_end_matches(['\\', '/']);
        if drive.is_empty() {
            PathBuf::from("C:\\")
        } else {
            PathBuf::from(format!("{drive}\\"))
        }
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/")
    }
}

/// The no-argument root before platform fallbacks: This Mac on
/// macOS regardless of home, the home folder elsewhere when it
/// is usable. `None` lets `default_root` apply its Windows-drive
/// or `/` fallback. Pure, so the macOS rule is tested on Linux CI.
fn no_arg_root(macos: bool, home: Option<PathBuf>) -> Option<PathBuf> {
    if macos {
        Some(PathBuf::from("/"))
    } else {
        home
    }
}

/// The exact single-argument macOS helper flags.
fn is_macos_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--menu-bar" | "--menu-scan" | "--link-app" | "--unlink-app"
    )
}

/// Run one macOS helper flag. Off macOS every one refuses the
/// same way and never opens a window.
#[cfg(not(target_os = "macos"))]
fn run_macos_flag(flag: &str) -> ExitCode {
    eprintln!("leech: {flag} is macOS only");
    ExitCode::FAILURE
}

/// Run one macOS helper flag (exact single argument, checked by
/// the caller).
#[cfg(target_os = "macos")]
fn run_macos_flag(flag: &str) -> ExitCode {
    match flag {
        "--menu-bar" => ExitCode::from(menu_bar::run_menu_bar()),
        "--menu-scan" => menu_scan(),
        "--link-app" => link_app(),
        "--unlink-app" => unlink_app(),
        _ => ExitCode::FAILURE,
    }
}

/// `--menu-scan` (upstream `time_scan(real_root("/"), now, true)`
/// then `save_summary`): scan the data volume once, store the
/// summary, print nothing. Exit 2 for an unusable `HOME` (unset,
/// relative, or `/`), 1 when capacity is unavailable, the scan
/// came back empty-incomplete, or the summary cannot be written;
/// 0 when stored — or when the support directory does not exist
/// and nothing was kept, as upstream reports success there too.
#[cfg(target_os = "macos")]
fn menu_scan() -> ExitCode {
    let Some(home) = platform::home_dir().filter(|home| engine::menu_summary::valid_home(home))
    else {
        return ExitCode::from(2);
    };
    let disk = scan(&platform::real_root(Path::new("/")));
    let space = volumes::space_of(Path::new("/"));
    if space.total == 0 {
        return ExitCode::FAILURE;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let Some(summary) = engine::menu_summary::summary_for_disk(&disk, space.free, now) else {
        return ExitCode::FAILURE;
    };
    match engine::menu_summary::save_summary(&home, &summary) {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// `--link-app`: link `~/Applications/Leech.app` to the bundle
/// this executable belongs to. Never replaces a real app or a
/// foreign link (see `platform::link_app`).
#[cfg(target_os = "macos")]
fn link_app() -> ExitCode {
    let Some(home) = platform::home_dir().filter(|home| engine::menu_summary::valid_home(home))
    else {
        eprintln!("leech: HOME is not a usable home directory");
        return ExitCode::FAILURE;
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("leech: cannot find this executable: {error}");
            return ExitCode::FAILURE;
        }
    };
    match platform::link_app(&home, &exe) {
        Ok(outcome) => {
            let dest = platform::app_link_path(&home);
            match outcome {
                platform::LinkOutcome::Linked => {
                    println!("Linked {} to Leech.app", dest.display())
                }
                platform::LinkOutcome::AlreadyLinked => {
                    println!("{} already links to Leech.app", dest.display())
                }
                platform::LinkOutcome::Updated => {
                    println!("Updated {} to this Leech.app", dest.display())
                }
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// `--unlink-app`: remove our `~/Applications/Leech.app` link.
/// Absent is success; a real app or foreign link stays.
#[cfg(target_os = "macos")]
fn unlink_app() -> ExitCode {
    let Some(home) = platform::home_dir().filter(|home| engine::menu_summary::valid_home(home))
    else {
        eprintln!("leech: HOME is not a usable home directory");
        return ExitCode::FAILURE;
    };
    let exe = std::env::current_exe().ok();
    match platform::unlink_app(&home, exe.as_deref()) {
        Ok(platform::UnlinkOutcome::Unlinked) => {
            println!("Removed {}", platform::app_link_path(&home).display());
            ExitCode::SUCCESS
        }
        Ok(platform::UnlinkOutcome::Absent) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// Collapse `.` and `..` components lexically, without touching the
/// filesystem (upstream `std.path.normalize_in(.Windows, ...)`). A
/// `..` at the root stays at the root; leading `..` in a relative
/// path is kept. Compiled on other platforms only for its test,
/// hence the cfg.
#[cfg(any(windows, test))]
fn normalize_root(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    // Rooted is tracked separately from `is_absolute`: on Windows
    // a root-relative path (`\etc`) has a root but no drive
    // prefix, so `is_absolute` is false, yet a `..` there still
    // stays at the root instead of being kept like a relative
    // path's leading `..`.
    let mut rooted = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) => out.push(component.as_os_str()),
            Component::RootDir => {
                rooted = true;
                out.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

/// Upstream `shots.blood`: scan once, then write BGRA frames between
/// FROM and TO seconds on a 60 fps clock, one in every EVERY frames.
/// SPEED plays the scan back faster than real time. No MODE, `flow`,
/// `intro` and unknown words play the scripted visit
/// ([`render_visit`]); the explicit material words paint the treemap
/// alone, where SPEED drives the tiles' growth progress (see
/// `engine::render` for how that playback is approximated). Exit
/// codes match upstream: 2 for a missing FROM/TO, 5 when writing a
/// frame fails (broken pipe included), 0 after the stderr summary.
fn render_scan(root: &std::path::Path, args: &[String]) -> ExitCode {
    if args.len() < 2 {
        eprintln!("usage: leech ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]");
        return ExitCode::from(2);
    }
    // Upstream defaults for unparsable numbers: FROM/TO 0, SPEED and
    // EVERY 1; EVERY is clamped to at least 1.
    let from: f64 = args[0].parse().unwrap_or(0.0);
    let to: f64 = args[1].parse().unwrap_or(0.0);
    let speed: f64 = args
        .get(2)
        .map(|arg| arg.parse().unwrap_or(1.0))
        .unwrap_or(1.0);
    let every: u64 = args
        .get(3)
        .map(|arg| arg.parse::<f64>().unwrap_or(1.0) as u64)
        .unwrap_or(1)
        .max(1);
    let mode_arg = args.get(4).map(String::as_str).unwrap_or("");
    // Upstream's shape: no MODE, `flow`, `intro` — and any unknown
    // word, which falls through upstream's mode match — play the
    // scripted visit. The explicit material words keep the
    // treemap-only painter below.
    match mode_arg {
        "" | "flow" | "intro" => {
            return render_visit(root, from, to, speed, every, parse_visit_script(mode_arg));
        }
        "flat" => {}
        "liquid" | "3d" | "three-d" | "threed" => {
            eprintln!("leech: {mode_arg} is a CPU approximation of the shader material")
        }
        other => {
            eprintln!("leech: unknown mode {other}, running the default scripted visit");
            return render_visit(root, from, to, speed, every, VisitScript::Default);
        }
    }
    let mode = parse_render_mode(mode_arg);

    let scan_start = Instant::now();
    let disk = scan(root);
    let scan_seconds = scan_start.elapsed().as_secs_f64();

    let spec = FrameSpec::UPSTREAM;
    let last = (to * 60.0) as u64;
    let mut cells = cell_count_mode(&disk, spec, mode);
    let mut busiest = Duration::ZERO;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::with_capacity(spec.byte_len(), stdout.lock());
    for frame in 0..last {
        if (frame as f64) < from * 60.0 || frame % every != 0 {
            continue;
        }
        // Upstream times every frame's advance+draw, written or not;
        // the flat renderer is stateless, so only written frames are
        // rasterized and timed.
        let frame_start = Instant::now();
        let progress = playback_progress(frame, speed, scan_seconds);
        let rendered = render_at_mode(&disk, spec, progress, mode);
        busiest = busiest.max(frame_start.elapsed());
        cells = rendered.cells;
        if out.write_all(&rendered.pixels).is_err() {
            return ExitCode::from(5);
        }
    }
    if out.flush().is_err() {
        return ExitCode::from(5);
    }

    // The frame at which the played-back scan finished, as upstream
    // reports it: capped at the last frame actually stepped.
    let scan_end_frame = if speed > 0.0 {
        ((scan_seconds / speed) * 60.0).ceil() as u64
    } else {
        last
    };
    let end = scan_end_frame.min(last.saturating_sub(1));
    eprintln!(
        "{} cells, slowest frame on the CPU {} µs, scan ended at {} s",
        cells,
        busiest.as_micros(),
        fixed1(end as f64 / 60.0)
    );
    ExitCode::SUCCESS
}

/// The scripted visit (`engine::visit`): scan once while recording
/// progress snapshots as a playback tape, then step the script on
/// the 60 fps clock after the tape ends, painting the full-window
/// shot layout at 2x. Exit codes match upstream `shots.blood`: 5
/// when writing a frame fails, 0 after the stderr summary. The tape
/// holds partial disks as top-level folders land (thinned to about
/// one snapshot per frame of scan time), not upstream's per-batch
/// arrivals; the script timings and actions are upstream's.
fn render_visit(
    root: &std::path::Path,
    from: f64,
    to: f64,
    speed: f64,
    every: u64,
    script: VisitScript,
) -> ExitCode {
    let tape: Arc<Mutex<Vec<(Duration, Disk)>>> = Arc::new(Mutex::new(Vec::new()));
    let scan_start = Instant::now();
    let progress: ProgressFn = {
        let tape = tape.clone();
        Arc::new(move |disk: Disk| {
            let at = scan_start.elapsed();
            let mut tape = tape.lock().unwrap_or_else(|e| e.into_inner());
            if tape
                .last()
                .is_some_and(|(last, _)| at.saturating_sub(*last) < Duration::from_millis(16))
            {
                return;
            }
            if tape.len() >= 600 {
                // Keep every other snapshot: the tape stays bounded
                // however long the scan ran.
                let mut keep = false;
                tape.retain(|_| {
                    keep = !keep;
                    keep
                });
            }
            tape.push((at, disk));
        })
    };
    let disk = scan_with(
        root,
        Arc::new(AtomicBool::new(false)),
        Some(progress.clone()),
    );
    let scan_seconds = scan_start.elapsed().as_secs_f64();
    drop(progress);
    let tape: Vec<(Duration, Disk)> = match Arc::try_unwrap(tape) {
        Ok(tape) => tape.into_inner().unwrap_or_default(),
        Err(tape) => tape.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut state = VisitState::new(&disk, script, now);
    state.reading = true;
    let mut painter = VisitPainter::new();
    let spec = FrameSpec::UPSTREAM;
    let last = (to * 60.0) as u64;
    let mut cells = visit_cell_count(&disk, &state);
    let mut busiest = Duration::ZERO;
    let mut end: u64 = 0;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::with_capacity(spec.byte_len(), stdout.lock());
    for frame in 0..last {
        let frame_start = Instant::now();
        // While the tape plays, merge every snapshot due by this
        // frame's playback time; the frame the tape runs out is the
        // scan's end, and the script starts on the next frame
        // (upstream `render` in `shots.blood`).
        let paint_disk: &Disk = if state.reading {
            let until = if speed > 0.0 {
                frame as f64 * speed / 60.0
            } else {
                0.0
            };
            if speed > 0.0 && until >= scan_seconds {
                state.reading = false;
                end = frame;
                &disk
            } else {
                tape.iter()
                    .rev()
                    .find(|(at, _)| at.as_secs_f64() <= until)
                    .or_else(|| tape.first())
                    .map(|(_, snapshot)| snapshot)
                    .unwrap_or(&disk)
            }
        } else {
            state.advance_script(&disk, frame - end);
            &disk
        };
        if (frame as f64) < from * 60.0 || frame % every != 0 {
            // Upstream advances and draws every frame, written or
            // not; the script state advances here too, only the
            // rasterizing is skipped for unwritten frames.
            busiest = busiest.max(frame_start.elapsed());
            continue;
        }
        let rendered = painter.paint(paint_disk, &state, now, scan_seconds);
        busiest = busiest.max(frame_start.elapsed());
        cells = rendered.cells;
        if out.write_all(&rendered.pixels).is_err() {
            return ExitCode::from(5);
        }
    }
    if out.flush().is_err() {
        return ExitCode::from(5);
    }
    let end = end.min(last.saturating_sub(1));
    eprintln!(
        "{} cells, slowest frame on the CPU {} µs, scan ended at {} s",
        cells,
        busiest.as_micros(),
        fixed1(end as f64 / 60.0)
    );
    ExitCode::SUCCESS
}

/// Upstream `fixed(v, 1)`: one decimal, rounded half up.
fn fixed1(value: f64) -> String {
    let scaled = (value * 10.0 + 0.5) as u64;
    format!("{}.{}", scaled / 10, scaled % 10)
}

/// `--shot OUT.png [flat|3d]`: scan once, write the full-window
/// 1440x900 proof PNG (see `engine::render::render_shot`). Exit 2
/// without an output path, 5 when writing fails.
fn shot_scan(root: &std::path::Path, args: &[String]) -> ExitCode {
    let Some(out) = args.first() else {
        eprintln!("usage: leech ROOT --shot OUT.png [flat|3d|review|updates|menu-bar]");
        return ExitCode::from(2);
    };
    let mode = parse_shot_mode(args.get(1).map(String::as_str).unwrap_or("flat"));
    let scan_start = Instant::now();
    let disk = scan(root);
    let scan_seconds = scan_start.elapsed().as_secs_f64();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (width, height, pixels) = render_shot_mode(&disk, mode, now, scan_seconds);
    let png = encode_png(width, height, &pixels);
    match std::fs::write(out, &png) {
        Ok(()) => {
            eprintln!("wrote {out} ({width}x{height}, {} bytes)", png.len());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("leech: cannot write {out}: {error}");
            ExitCode::from(5)
        }
    }
}

/// Upstream `time_scan` output shape:
/// ```text
/// 4 files, 7 nodes, 0 private, 2 MB, 2 MB bloat in 2 items
/// read 4 ms, finish 0 ms
///   0 linked worktrees
///   2 MB  1  node_modules
/// ```
fn time_scan(root: &std::path::Path) -> ExitCode {
    let start = Instant::now();
    let disk = scan(root);
    let read = start.elapsed();
    let finish_start = Instant::now();
    let mut out = format!(
        "{} files, {} nodes, {} private, {}, {} bloat in {} items\n",
        count_text(disk.files),
        count_text(disk.nodes),
        count_text(disk.denied),
        size_text(disk.root.bytes),
        size_text(disk.bloat_bytes),
        count_text(
            disk.items
                .iter()
                .filter(|item| item.kind != engine::classify::Kind::Tree)
                .count() as u64
        ),
    );
    out.push_str(&format!(
        "read {} ms, finish {} ms\n",
        read.as_millis(),
        finish_start.elapsed().as_millis()
    ));
    // Windows sizes are logical lengths, not allocated blocks;
    // upstream says so on its own line, in this position.
    #[cfg(windows)]
    out.push_str("Sizes are logical file lengths, not estimates of space freed.\n");
    out.push_str(&format!(
        "  {} linked worktrees\n",
        count_text(disk.linked_worktrees)
    ));
    for kind in kinds_in_order() {
        let sum = disk.sums[kind.index()];
        if sum.count > 0 {
            out.push_str(&format!(
                "  {}\t{}\t{}\n",
                size_text(sum.bytes),
                sum.count,
                kind.label()
            ));
        }
    }
    print!("{out}");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_flags_are_exact_single_arguments() {
        for flag in ["--menu-bar", "--menu-scan", "--link-app", "--unlink-app"] {
            assert!(is_macos_flag(flag), "{flag}");
        }
        for other in ["--menu", "--menu-bar=x", "menu-bar", "--time", "/"] {
            assert!(!is_macos_flag(other), "{other}");
        }
    }

    #[test]
    fn no_arg_root_is_this_mac_on_macos_home_elsewhere() {
        // macOS: `/` even with a perfectly good home.
        assert_eq!(
            no_arg_root(true, Some(PathBuf::from("/Users/me"))),
            Some(PathBuf::from("/"))
        );
        assert_eq!(no_arg_root(true, None), Some(PathBuf::from("/")));
        // Elsewhere: home when usable, fallback when not.
        assert_eq!(
            no_arg_root(false, Some(PathBuf::from("/home/me"))),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(no_arg_root(false, None), None);
    }

    #[test]
    fn normalize_root_collapses_dot_and_dotdot() {
        assert_eq!(
            normalize_root(Path::new("/Users/me/../me/proj")),
            PathBuf::from("/Users/me/proj")
        );
        assert_eq!(
            normalize_root(Path::new("/Users/./me//proj/")),
            PathBuf::from("/Users/me/proj")
        );
        // `..` at the root stays at the root.
        assert_eq!(normalize_root(Path::new("/../etc")), PathBuf::from("/etc"));
        // Leading `..` in a relative path is kept.
        assert_eq!(
            normalize_root(Path::new("../a/../b")),
            PathBuf::from("../b")
        );
        #[cfg(windows)]
        assert_eq!(
            normalize_root(Path::new("C:\\Users\\me\\..\\me\\proj")),
            PathBuf::from("C:\\Users\\me\\proj")
        );
    }
}
