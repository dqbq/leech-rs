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
use std::path::PathBuf;
use std::path::{Component, Path};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::format::{count_text, size_text};
use engine::render::{
    FrameSpec, cell_count_mode, encode_png, parse_render_mode, parse_shot_mode, playback_progress,
    render_at_mode, render_frame_count, render_shot_mode,
};
use engine::scan::{Disk, ProgressFn, kinds_in_order, scan, scan_with};
use engine::visit::{VisitPainter, VisitScript, VisitState, parse_visit_script, visit_cell_count};

/// Write one line to stderr, ignoring failure: a closed stderr
/// (broken pipe) must never panic the process the way `eprintln!`
/// does.
fn err_line(message: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

/// Write text to stdout; `false` when it could not be written
/// (broken pipe included), so callers whose output *is* the
/// product can exit non-zero instead of panicking in `println!`.
fn out_text(text: &str) -> bool {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(text.as_bytes()).is_ok() && stdout.flush().is_ok()
}

/// What the command line asked for, after strict parsing.
#[derive(Debug, PartialEq, Eq)]
enum Cli {
    Help,
    MacFlag(String),
    Run { root: Option<String>, mode: CliMode },
}

#[derive(Debug, PartialEq, Eq)]
enum CliMode {
    Gui,
    Time,
    Render(Vec<String>),
    Shot(Vec<String>),
}

/// Strict CLI grammar. Anything outside it is an error (exit 2),
/// never a guess: an unknown flag must not fall through to root
/// parsing and open a window, and `--help`/`-h` and the macOS
/// helper flags are exact sole arguments. `--` separates: every
/// argument after it is positional, so a folder literally named
/// `--time` is `leech-rs -- --time`.
///
/// ```text
/// leech-rs [--] [ROOT] [--time]
/// leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]
/// leech-rs ROOT --shot OUT.png [MODE]
/// leech-rs --help | -h
/// leech-rs --menu-bar | --menu-scan | --link-app | --unlink-app
/// ```
fn parse_cli(args: &[String]) -> Result<Cli, String> {
    let Some(first) = args.first() else {
        return Ok(Cli::Run {
            root: None,
            mode: CliMode::Gui,
        });
    };
    if first == "--" {
        return match &args[1..] {
            [] => Ok(Cli::Run {
                root: None,
                mode: CliMode::Gui,
            }),
            [root] => Ok(Cli::Run {
                root: Some(root.clone()),
                mode: CliMode::Gui,
            }),
            _ => Err("leech: expected at most one ROOT after --".to_string()),
        };
    }
    if first == "--help" || first == "-h" {
        if args.len() == 1 {
            return Ok(Cli::Help);
        }
        return Err(format!("leech: {first} takes no other arguments"));
    }
    if is_macos_flag(first) {
        if args.len() == 1 {
            return Ok(Cli::MacFlag(first.clone()));
        }
        return Err(format!("leech: {first} takes no other arguments"));
    }
    if first == "--time" && args.len() == 1 {
        return Ok(Cli::Run {
            root: None,
            mode: CliMode::Time,
        });
    }
    if first.starts_with('-') && first != "-" {
        return Err(format!("leech: unknown flag {first}"));
    }
    let root = Some(first.clone());
    match &args[1..] {
        [] => Ok(Cli::Run {
            root,
            mode: CliMode::Gui,
        }),
        [flag] if flag == "--time" => Ok(Cli::Run {
            root,
            mode: CliMode::Time,
        }),
        [flag, rest @ ..] if flag == "--render" => {
            if (2..=5).contains(&rest.len()) {
                Ok(Cli::Run {
                    root,
                    mode: CliMode::Render(rest.to_vec()),
                })
            } else {
                Err("usage: leech ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]".to_string())
            }
        }
        [flag, rest @ ..] if flag == "--shot" => {
            let mode_ok = rest.get(1).is_none_or(|mode| {
                matches!(
                    mode.as_str(),
                    "flat" | "3d" | "three-d" | "review" | "updates" | "menu-bar" | "menu"
                )
            });
            if (1..=2).contains(&rest.len()) && mode_ok {
                Ok(Cli::Run {
                    root,
                    mode: CliMode::Shot(rest.to_vec()),
                })
            } else {
                Err(
                    "usage: leech ROOT --shot OUT.png [flat|3d|review|updates|menu-bar]"
                        .to_string(),
                )
            }
        }
        [flag, ..] if flag.starts_with('-') => Err(format!("leech: unknown flag {flag}")),
        [extra, ..] => Err(format!("leech: unexpected argument {extra}")),
    }
}

const HELP: &str = "\
Usage: leech-rs [--] [ROOT] [--time]
       leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]
       leech-rs ROOT --shot OUT.png [flat|3d|review|updates|menu-bar]
       leech-rs --menu-bar | --menu-scan | --link-app | --unlink-app

Scan ROOT (default: This Mac on macOS, your home directory
elsewhere) and show what is
taking space. --time prints scan statistics, no window.
On macOS, --menu-bar runs the menu bar helper, --menu-scan
scans This Mac once and stores the menu summary, and
--link-app / --unlink-app manage the ~/Applications link.
--shot writes a 1440x900 PNG of the full window layout
(header, sidebar, marble tiles) without opening a window;
--render writes 2880x1800 BGRA frames to stdout between
FROM and TO seconds on a 60 fps clock, for piping to
ffmpeg. SPEED plays the scan faster than real time,
EVERY writes one frame in every N. With no MODE, flow,
intro, or an unknown word it plays upstream's scripted
visit over the full-window layout; flat, liquid and 3d
select the treemap material instead. Liquid and 3d are
CPU approximations of the shader material, not
pixel-identical to it.
";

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
                err_line("leech: Choose a folder with a valid Unicode path.");
                return ExitCode::from(2);
            }
        }
    }
    let (root_arg, mode) = match parse_cli(&args) {
        Ok(Cli::Help) => {
            return if out_text(HELP) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(5)
            };
        }
        Ok(Cli::MacFlag(flag)) => return run_macos_flag(&flag),
        Ok(Cli::Run { root, mode }) => (root, mode),
        Err(message) => {
            err_line(&message);
            return ExitCode::from(2);
        }
    };

    let root: PathBuf = match root_arg {
        Some(path) => {
            let path = PathBuf::from(path);
            let joined = if path.is_absolute() {
                path
            } else {
                // Upstream `windows_root` joins against the working
                // directory, falling back to home when there is none.
                // `home_dir` rejects a relative HOME, so the fallback
                // can never retarget the join at the cwd by stealth.
                let cwd = std::env::current_dir()
                    .ok()
                    .filter(|cwd| cwd.is_absolute())
                    .or_else(platform::home_dir)
                    .unwrap_or_else(|| PathBuf::from("/"));
                cwd.join(path)
            };
            // Normalize lexically on every platform, so
            // `~/proj/../proj` (or `C:\\Users\\me\\..\\me`)
            // scans and displays as the folder it names.
            normalize_root(&joined)
        }
        None => default_root(),
    };

    if !root.exists() {
        err_line(&format!("leech: {} does not exist", root.display()));
        return ExitCode::FAILURE;
    }
    // Upstream: a file root is an error on Windows; on Unix the scan
    // simply comes back denied/empty.
    #[cfg(windows)]
    if !root.is_dir() {
        err_line(&format!("leech: {} is not a folder", root.display()));
        return ExitCode::FAILURE;
    }

    // Scan entry choke point: the display root stays what the
    // user named (`/` for This Mac), the walked root is where
    // the files really are (`/System/Volumes/Data` on macOS).
    // The window receives the display root and applies
    // `platform::real_root` at its own scan entry.
    let scan_root = platform::real_root(&root);
    match mode {
        CliMode::Render(render_args) => render_scan(&scan_root, &render_args),
        CliMode::Shot(shot_args) => shot_scan(&scan_root, &shot_args),
        CliMode::Time => time_scan(&scan_root),
        CliMode::Gui => {
            ui::run(root);
            ExitCode::SUCCESS
        }
    }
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
        system_drive_root(std::env::var("SystemDrive").ok().as_deref())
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

/// The Windows fallback root from `%SystemDrive%`: only a bare
/// drive letter (`C:`, optionally slash-terminated) is trusted;
/// anything else — a path, a UNC share, junk — falls back to
/// `C:\\`, so a poisoned environment cannot aim the default scan
/// at an arbitrary folder.
#[cfg(any(windows, test))]
fn system_drive_root(value: Option<&str>) -> PathBuf {
    let drive = value.unwrap_or("").trim_end_matches(['\\', '/']);
    let bytes = drive.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        PathBuf::from(format!("{drive}\\"))
    } else {
        PathBuf::from(r"C:\")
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
    err_line(&format!("leech: {flag} is macOS only"));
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
        err_line("leech: HOME is not a usable home directory");
        return ExitCode::FAILURE;
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            err_line(&format!("leech: cannot find this executable: {error}"));
            return ExitCode::FAILURE;
        }
    };
    match platform::link_app(&home, &exe) {
        Ok(outcome) => {
            let dest = platform::app_link_path(&home);
            match outcome {
                platform::LinkOutcome::Linked => {
                    let _ = out_text(&format!("Linked {} to Leech.app\n", dest.display()));
                }
                platform::LinkOutcome::AlreadyLinked => {
                    let _ = out_text(&format!("{} already links to Leech.app\n", dest.display()));
                }
                platform::LinkOutcome::Updated => {
                    let _ = out_text(&format!("Updated {} to this Leech.app\n", dest.display()));
                }
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            err_line(&message);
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
        err_line("leech: HOME is not a usable home directory");
        return ExitCode::FAILURE;
    };
    let exe = std::env::current_exe().ok();
    match platform::unlink_app(&home, exe.as_deref()) {
        Ok(platform::UnlinkOutcome::Unlinked) => {
            let _ = out_text(&format!(
                "Removed {}\n",
                platform::app_link_path(&home).display()
            ));
            ExitCode::SUCCESS
        }
        Ok(platform::UnlinkOutcome::Absent) => ExitCode::SUCCESS,
        Err(message) => {
            err_line(&message);
            ExitCode::FAILURE
        }
    }
}

/// Collapse `.` and `..` components lexically, without touching the
/// filesystem (upstream `std.path.normalize_in(.Windows, ...)`,
/// applied on every platform). A `..` at the root stays at the
/// root; leading `..` in a relative path is kept. An empty result
/// (`.` alone) normalizes to `.`, never to an empty path.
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
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Longest `--render` span accepted, in seconds. At 60 fps of
/// 2880x1800 BGRA one hour is already ~4.5 TB of frames; an
/// uncapped `TO` (or `inf`) would run until the disk or the
/// pipe gave out.
const MAX_RENDER_SECONDS: f64 = 3600.0;

/// Parse one `--render` number strictly: it must parse, be
/// finite (`inf`/`NaN`/`1e999` are refused, not defaulted), and
/// lie in `min..=max`.
fn render_number(arg: &str, name: &str, min: f64, max: f64) -> Result<f64, String> {
    let value: f64 = arg
        .parse()
        .map_err(|_| format!("leech: --render {name} is not a number: {arg}"))?;
    if !value.is_finite() || value < min || value > max {
        return Err(format!(
            "leech: --render {name} must be finite and between {min} and {max}: {arg}"
        ));
    }
    Ok(value)
}

/// The validated `--render` numbers: `(from, to, speed, every)`.
fn render_numbers(args: &[String]) -> Result<(f64, f64, f64, u64), String> {
    let from = render_number(&args[0], "FROM", 0.0, MAX_RENDER_SECONDS)?;
    let to = render_number(&args[1], "TO", 0.0, MAX_RENDER_SECONDS)?;
    if from > to {
        return Err(format!("leech: --render FROM ({from}) is after TO ({to})"));
    }
    // TO must name a whole frame count on the 60 fps clock; a
    // non-finite or negative TO has none (render_number already
    // bounds it, this keeps the frame cast honest).
    if render_frame_count(to).is_none() {
        return Err(format!(
            "leech: --render TO must be finite and between 0 and {MAX_RENDER_SECONDS}: {}",
            args[1]
        ));
    }
    let speed = match args.get(2) {
        Some(arg) => render_number(arg, "SPEED", f64::MIN_POSITIVE, 1000.0)?,
        None => 1.0,
    };
    let every = match args.get(3) {
        Some(arg) => render_number(arg, "EVERY", 1.0, 1_000_000.0)? as u64,
        None => 1,
    };
    Ok((from, to, speed, every.max(1)))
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
        err_line("usage: leech ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]");
        return ExitCode::from(2);
    }
    let (from, to, speed, every) = match render_numbers(args) {
        Ok(numbers) => numbers,
        Err(message) => {
            err_line(&message);
            return ExitCode::from(2);
        }
    };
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
            err_line(&format!(
                "leech: {mode_arg} is a CPU approximation of the shader material"
            ));
        }
        other => {
            err_line(&format!(
                "leech: unknown mode {other}, running the default scripted visit"
            ));
            return render_visit(root, from, to, speed, every, VisitScript::Default);
        }
    }
    let mode = parse_render_mode(mode_arg);

    let scan_start = Instant::now();
    let disk = scan(root);
    let scan_seconds = scan_start.elapsed().as_secs_f64();

    let spec = FrameSpec::UPSTREAM;
    let last = render_frame_count(to).unwrap_or(0);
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
    err_line(&format!(
        "{} cells, slowest frame on the CPU {} µs, scan ended at {} s",
        cells,
        busiest.as_micros(),
        fixed1(end as f64 / 60.0)
    ));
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
    let last = render_frame_count(to).unwrap_or(0);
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
    err_line(&format!(
        "{} cells, slowest frame on the CPU {} µs, scan ended at {} s",
        cells,
        busiest.as_micros(),
        fixed1(end as f64 / 60.0)
    ));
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
        err_line("usage: leech ROOT --shot OUT.png [flat|3d|review|updates|menu-bar]");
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
            err_line(&format!(
                "wrote {out} ({width}x{height}, {} bytes)",
                png.len()
            ));
            ExitCode::SUCCESS
        }
        Err(error) => {
            err_line(&format!("leech: cannot write {out}: {error}"));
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
    if out_text(&out) {
        ExitCode::SUCCESS
    } else {
        // Broken pipe: the statistics were the product.
        ExitCode::from(5)
    }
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

    fn cli(args: &[&str]) -> Result<Cli, String> {
        parse_cli(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn cli_grammar_is_strict() {
        assert_eq!(
            cli(&[]),
            Ok(Cli::Run {
                root: None,
                mode: CliMode::Gui
            })
        );
        assert_eq!(cli(&["--help"]), Ok(Cli::Help));
        assert_eq!(cli(&["-h"]), Ok(Cli::Help));
        // Help and helper flags are sole arguments only.
        assert!(cli(&["--help", "/tmp"]).is_err());
        assert!(cli(&["/tmp", "--help"]).is_err());
        assert!(cli(&["--menu-bar", "/tmp"]).is_err());
        assert_eq!(
            cli(&["--menu-bar"]),
            Ok(Cli::MacFlag("--menu-bar".to_string()))
        );
        // Unknown flags never fall through to a root.
        assert!(cli(&["--bogus"]).is_err());
        assert!(cli(&["/tmp", "--bogus"]).is_err());
        assert!(cli(&["-x"]).is_err());
        assert!(cli(&["--render", "0", "1"]).is_err());
        assert!(cli(&["--shot", "out.png"]).is_err());
        // Modes and arity.
        assert_eq!(
            cli(&["--time"]),
            Ok(Cli::Run {
                root: None,
                mode: CliMode::Time
            })
        );
        assert!(matches!(
            cli(&["/tmp", "--time"]),
            Ok(Cli::Run {
                mode: CliMode::Time,
                ..
            })
        ));
        assert!(cli(&["/tmp", "--time", "extra"]).is_err());
        assert!(cli(&["/tmp", "/other"]).is_err());
        assert!(cli(&["/tmp", "--render", "0"]).is_err());
        assert!(cli(&["/tmp", "--render", "0", "1", "1", "1", "flat", "extra"]).is_err());
        assert!(matches!(
            cli(&["/tmp", "--render", "0", "1"]),
            Ok(Cli::Run {
                mode: CliMode::Render(_),
                ..
            })
        ));
        assert!(cli(&["/tmp", "--shot"]).is_err());
        assert!(cli(&["/tmp", "--shot", "out.png", "bogus"]).is_err());
        assert!(matches!(
            cli(&["/tmp", "--shot", "out.png", "3d"]),
            Ok(Cli::Run {
                mode: CliMode::Shot(_),
                ..
            })
        ));
        // `--` makes flag-shaped roots positional.
        assert_eq!(
            cli(&["--", "--time"]),
            Ok(Cli::Run {
                root: Some("--time".to_string()),
                mode: CliMode::Gui
            })
        );
        assert!(cli(&["--", "/tmp", "/other"]).is_err());
    }

    #[test]
    fn render_numbers_reject_non_finite_and_uncapped() {
        let ok =
            |args: &[&str]| render_numbers(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(ok(&["0", "0.05"]), Ok((0.0, 0.05, 1.0, 1)));
        assert_eq!(ok(&["0", "2", "4", "3"]), Ok((0.0, 2.0, 4.0, 3)));
        for bad in [
            vec!["inf", "1"],
            vec!["0", "inf"],
            vec!["0", "NaN"],
            vec!["0", "1e999"],
            vec!["0", "3601"],
            vec!["-1", "1"],
            vec!["2", "1"],
            vec!["0", "1", "0"],
            vec!["0", "1", "-2"],
            vec!["0", "1", "inf"],
            vec!["0", "1", "1", "0"],
            vec!["soon", "1"],
        ] {
            assert!(ok(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn system_drive_only_trusts_a_bare_drive_letter() {
        assert_eq!(system_drive_root(Some("D:")), PathBuf::from(r"D:\"));
        assert_eq!(system_drive_root(Some(r"d:\")), PathBuf::from(r"d:\"));
        for bad in [
            None,
            Some(""),
            Some(r"\\server\share"),
            Some(r"C:\Windows"),
            Some("junk"),
        ] {
            assert_eq!(system_drive_root(bad), PathBuf::from(r"C:\"), "{bad:?}");
        }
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
