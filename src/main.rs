//! Leech, ported to Rust with GPUI.
//!
//! Usage: `leech-rs [ROOT] [--time]`
//! Without arguments it scans the home directory in a window.
//! `--time` prints scan statistics without opening a window,
//! matching the upstream output shape.

mod engine;
mod platform;
mod ui;
mod volumes;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use engine::format::{count_text, size_text};
use engine::scan::{kinds_in_order, scan};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage: leech-rs [ROOT] [--time]");
        println!();
        println!("Scan ROOT (default: your home directory) and show what is");
        println!("taking space. --time prints scan statistics, no window.");
        return ExitCode::SUCCESS;
    }

    let time_mode = args.iter().any(|a| a == "--time");
    let root_arg = args.iter().find(|a| !a.starts_with("--"));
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

    if time_mode {
        return time_scan(&root);
    }

    ui::run(root);
    ExitCode::SUCCESS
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
