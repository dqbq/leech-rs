# Leech (Rust + GPUI port)

A native disk explorer: scan a folder, see a treemap of what takes space,
and spot the folders a tool can build or download again — `node_modules`,
Cargo `target`, caches, AI models and friends, shown in red.

This is a Rust port of [cyriltovena/leech](https://github.com/cyriltovena/leech)
(originally written in [Blood](https://github.com/anomalyco/blood)), using
[GPUI](https://gpui.rs) 0.3.0 for the window. MIT licensed; see
[LICENSE](LICENSE) for attribution.

## Status

Wave 1 — core loop, **not parity yet**. What works:

- Parallel scan with upstream semantics: allocated blocks, mounted
  subdirectories skipped, directory symlinks not followed, hard links
  counted once, unreadable folders reported as private.
- Bloat classification ported rule-for-rule from upstream `bloat.blood`
  (15 categories).
- Squarified treemap with labels, header summary, click a folder to
  enter it, Esc/Backspace or **Up** to go back, Ctrl+R / **Rescan**.
- `leech-rs ROOT --time` prints scan statistics without a window, in the
  upstream output shape.

The full feature-by-feature contract, including everything still missing
(search/filters, cleanup + Trash, worktrees, 3D/liquid view, updates,
menu bar, Windows), is in [docs/PARITY.md](docs/PARITY.md).

## Run

```sh
cargo run --release -- "$HOME"
cargo run --release -- "$HOME" --time
```

Without a path it scans your home directory.

## Requirements

- Rust latest stable (GPUI tracks latest stable; edition 2024).
- Linux: a Vulkan driver and a Wayland or X11 session for the window.
  Build dependencies on Debian/Ubuntu:

  ```sh
  sudo apt-get install -y build-essential pkg-config libfontconfig-dev \
    libwayland-dev libx11-xcb-dev libxcb1-dev libxcb-randr0-dev \
    libxcb-xfixes0-dev libxkbcommon-dev libxkbcommon-x11-dev libvulkan1
  ```

- macOS: builds in CI with GPUI's `runtime_shaders` feature.

**Check each path before you move it.** Leech identifies cleanup
candidates by file and folder names; a match can still contain files
you need.

## Development

Verification is GitHub Actions CI only: `cargo fmt --check`,
`cargo clippy -- -D warnings`, `cargo test`, release build, and a CLI
smoke test on Linux; clippy/test/build on macOS.
