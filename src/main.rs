//! Leech, ported to Rust with GPUI.
//!
//! Usage: `leech-rs [ROOT] [--time]`
//!        `leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]`
//! Without arguments it scans the home directory in a window.
//! `--time` prints scan statistics without opening a window,
//! matching the upstream output shape. `--render` writes BGRA
//! treemap frames to stdout on a 60 fps clock, as upstream does;
//! MODE is `flat` (the default), `liquid` or `3d` (upstream's
//! scripted `flow` / `intro` render as liquid). Liquid and 3D are
//! CPU approximations of the upstream shader material, not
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
mod platform;
mod ui;
mod volumes;

use std::io::Write;
use std::path::PathBuf;
#[cfg(any(windows, test))]
use std::path::{Component, Path};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use engine::format::{count_text, size_text};
use engine::render::{
    FrameSpec, cell_count_mode, encode_png, parse_render_mode, playback_progress, render_at_mode,
    render_shot,
};
use engine::scan::{kinds_in_order, scan};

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
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: leech-rs [ROOT] [--time]");
        println!("       leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]");
        println!("       leech-rs ROOT --shot OUT.png [flat|3d]");
        println!();
        println!("Scan ROOT (default: your home directory) and show what is");
        println!("taking space. --time prints scan statistics, no window.");
        println!("--shot writes a 1440x900 PNG of the full window layout");
        println!("(header, sidebar, marble tiles) without opening a window;");
        println!("--render writes 2880x1800 BGRA treemap frames to stdout");
        println!("between FROM and TO seconds on a 60 fps clock, for piping");
        println!("to ffmpeg. SPEED plays the scan faster than real time,");
        println!("EVERY writes one frame in every N. MODE is flat (the");
        println!("default), liquid or 3d; upstream's scripted flow/intro");
        println!("render as liquid, without the scripted actions. Liquid");
        println!("and 3d are CPU approximations of the shader material,");
        println!("not pixel-identical to it.");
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

    if let Some(render_args) = render_args {
        return render_scan(&root, render_args);
    }
    if let Some(shot_args) = shot_args {
        return shot_scan(&root, shot_args);
    }
    if time_mode {
        return time_scan(&root);
    }

    ui::run(root);
    ExitCode::SUCCESS
}

/// The folder scanned with no argument: the home directory when it
/// is a real folder. On Windows that is `%USERPROFILE%`, falling
/// back to the system drive root (`%SystemDrive%`, upstream
/// `windows_start`) when the profile is missing or unreadable as a
/// folder; elsewhere `$HOME`, falling back to `/`.
fn default_root() -> PathBuf {
    if let Some(home) = platform::home_dir().filter(|home| home.is_dir()) {
        return home;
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
/// SPEED plays the scan back faster than real time; here that drives
/// the tiles' growth progress (see `engine::render` for how the
/// playback is approximated). Exit codes match upstream: 2 for a
/// missing FROM/TO, 5 when writing a frame fails (broken pipe
/// included), 0 after the stderr summary.
fn render_scan(root: &std::path::Path, args: &[String]) -> ExitCode {
    if args.len() < 2 {
        eprintln!("usage: leech ROOT --render FROM TO [SPEED [EVERY [flat|liquid|3d]]]");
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
    let mode = parse_render_mode(mode_arg);
    // Honest notices: liquid/3D here are CPU approximations of the
    // upstream shader, and the scripted visits keep only the
    // material, not their actions. Unknown words render flat.
    match mode_arg {
        "" | "flat" => {}
        "flow" | "intro" => {
            eprintln!("leech: {mode_arg} scripted actions are not ported, rendering liquid")
        }
        "liquid" | "3d" | "three-d" | "threed" => {
            eprintln!("leech: {mode_arg} is a CPU approximation of the shader material")
        }
        other => eprintln!("leech: unknown mode {other}, rendering flat tiles"),
    }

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
        eprintln!("usage: leech ROOT --shot OUT.png [flat|3d]");
        return ExitCode::from(2);
    };
    let three_d = matches!(args.get(1).map(String::as_str), Some("3d" | "three-d"));
    let scan_start = Instant::now();
    let disk = scan(root);
    let scan_seconds = scan_start.elapsed().as_secs_f64();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (width, height, pixels) = render_shot(&disk, three_d, now, scan_seconds);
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
