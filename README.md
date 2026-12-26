# Leech (Rust + GPUI port)

A native disk explorer: scan a folder, see a treemap of what takes space,
and spot the folders a tool can build or download again — `node_modules`,
Cargo `target`, caches, AI models and friends, shown in red.

This is a Rust port of [cyriltovena/leech](https://github.com/cyriltovena/leech)
(originally written in [Blood](https://github.com/anomalyco/blood)), using
[GPUI](https://gpui.rs) 0.3.0 for the window. MIT licensed; see
[LICENSE](LICENSE) for attribution.

## Status

Wave 3 — **not parity yet** (40 DONE / 18 PARTIAL / 20 MISSING of 78
rows). What works:

- Parallel scan with upstream semantics: allocated blocks, mounted
  subdirectories skipped (device change + `statx` mount-root, so bind
  mounts too), directory symlinks not followed, hard links counted
  once, unreadable folders reported as private, `CACHEDIR.TAG`
  signature verified. The map draws live while scanning; starting a
  new scan cancels the old one.
- Bloat classification ported rule-for-rule from upstream `bloat.blood`
  (15 categories).
- Squarified treemap with labels, header summary, single-click to
  inspect, double-click to enter, breadcrumb click-to-jump, hover
  footer, Esc/Backspace or **Up** to go back, Ctrl+R / **Rescan**.
- Search + filters scoped to the current folder: AND terms over path
  and category, category multi-select, minimum size, unchanged-for
  age, Matches-only map resizing, Reset.
- Inspector sidebar (title, category, path, size, age, remedy) with
  Open / Reveal / Copy Path; folder picker (Ctrl+O, Zenity on Linux),
  Home and Volumes.
- Cleanup list with sort, paging, multi-select across pages, a review
  screen with arm/confirm, and **Move to Trash** (`gio trash` on
  Linux, `/usr/bin/trash` on macOS): the whole selection is
  revalidated against its scan-time identity before anything moves,
  and results are reported per item. Nothing is ever emptied.
- Linux managed trees (Nix store, cargo registry/git, Flatpak, distro
  caches, plus `CARGO_HOME`/`XDG_*`/`FLATPAK_*` configured roots) are
  measured inspect-only and can never be moved; protected state
  (`.var/app`, package-manager databases…) offers no cleanup at all.
- Linked git worktrees are detected during the scan, listed in
  Worktrees mode, counted by `--time`, and can be checked locally
  (branch, dirty, ahead/behind from cached refs — never fetches).
- Volume free/total gauge in the header and Volumes list; volume
  navigation validates the kernel mount id on Linux.
- `leech-rs ROOT --time` prints scan statistics without a window, in the
  upstream output shape.

The full feature-by-feature contract, including everything still missing
(3D/liquid view, updates, menu bar, Windows, single-binary release), is in
[docs/PARITY.md](docs/PARITY.md).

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
