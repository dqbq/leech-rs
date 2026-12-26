//! Leech, ported to Rust with GPUI.
//!
//! Usage: `leech-rs [ROOT] [--time]`
//!        `leech-rs ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]`
//! Without arguments it scans the home directory in a window.
//! `--time` prints scan statistics without opening a window,
//! matching the upstream output shape. `--render` writes BGRA
//! treemap frames to stdout on a 60 fps clock, as upstream does;
//! see `engine::render` for the flat-renderer deviations.

mod engine;
mod platform;
mod ui;
mod volumes;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use engine::format::{count_text, size_text};
use engine::render::{FrameSpec, cell_count, playback_progress, render_at};
use engine::scan::{kinds_in_order, scan};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: leech-rs [ROOT] [--time]");
        println!("       leech-rs ROOT --render FROM TO [SPEED [EVERY [flow|intro]]]");
        println!();
        println!("Scan ROOT (default: your home directory) and show what is");
        println!("taking space. --time prints scan statistics, no window.");
        println!("--render writes 2880x1800 BGRA treemap frames to stdout");
        println!("between FROM and TO seconds on a 60 fps clock, for piping");
        println!("to ffmpeg. SPEED plays the scan faster than real time,");
        println!("EVERY writes one frame in every N. The renderer is flat");
        println!("CPU tiles: no liquid shader, and flow/intro are accepted");
        println!("but render the same map as the default mode.");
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
    let time_mode = render_args.is_none() && args.iter().any(|a| a == "--time");
    let root_arg = if render_args.is_some() {
        args.first()
    } else {
        args.iter().find(|a| !a.starts_with("--"))
    };
    let root: PathBuf = match root_arg {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("/"))
                    .join(path)
            }
        }
        None => std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_dir())
            .unwrap_or_else(|| PathBuf::from("/")),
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
    if time_mode {
        return time_scan(&root);
    }

    ui::run(root);
    ExitCode::SUCCESS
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
    let mode = args.get(4).map(String::as_str).unwrap_or("");
    // Upstream's flat-fallback notice on Linux; this renderer is
    // always flat, and the scripted modes are not ported.
    #[cfg(target_os = "linux")]
    eprintln!("leech: liquid shader unavailable, rendering flat tiles");
    if !mode.is_empty() {
        eprintln!("leech: {mode} scripted actions are not ported, rendering the flat map");
    }

    let scan_start = Instant::now();
    let disk = scan(root);
    let scan_seconds = scan_start.elapsed().as_secs_f64();

    let spec = FrameSpec::UPSTREAM;
    let last = (to * 60.0) as u64;
    let mut cells = cell_count(&disk, spec);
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
        let rendered = render_at(&disk, spec, playback_progress(frame, speed, scan_seconds));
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
