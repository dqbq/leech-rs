# Leech (Rust + GPUI port)

A native disk explorer: scan a folder, see a treemap of what takes space,
and spot the folders a tool can build or download again — `node_modules`,
Cargo `target`, caches, AI models and friends, shown in red.

This is a Rust port of [cyriltovena/leech](https://github.com/cyriltovena/leech)
(originally written in [Blood](https://github.com/anomalyco/blood)), using
[GPUI](https://gpui.rs) 0.3.0 for the window. MIT licensed; see
[LICENSE](LICENSE) for attribution.

## Status

Wave 5 — **not parity yet** (45 DONE / 36 PARTIAL / 4 MISSING of 85
rows; the missing four are the macOS menu-bar helper, `--link-app`,
Homebrew-verified update install, and automatic idle updates). The
last seven rows are visual fidelity, added when it became clear the
earlier counts measured behaviour, not look: the window now follows
the upstream near-black/bone/blood layout (drop logo, serif
wordmark/total, search pill, 340pt sidebar with drop gauge, tube,
segmented filters, category bars and bulk checklist, marble-vein
tiles, 3D slabs with vein tube and LEVEL labels, review panel), but
every visual row is PARTIAL until a human compares the CI
`visual-proof` artifact and a real window against the upstream
screenshots. Typography uses bundled custom OFL fonts embedded in
the binary — Source Serif 4 Display (stand-in for upstream's New
York) and Inter Regular/Medium/SemiBold — in the window and in the
CPU `--shot`/`--render` paths; no system-font dependence. What works:

- Parallel scan with upstream semantics: allocated blocks, mounted
  subdirectories skipped (device change + `statx` mount-root, so bind
  mounts too), directory symlinks not followed, hard links counted
  once, unreadable folders reported as private, `CACHEDIR.TAG`
  signature verified. The map draws live while scanning; starting a
  new scan cancels the old one.
- Bloat classification ported rule-for-rule from upstream `bloat.blood`
  (15 categories).
- Squarified treemap with nested titled folder frames and
  single-child chain collapse, labels, header summary with cleanup
  estimate tube, single-click to inspect, double-click to enter,
  breadcrumb click-to-jump, This Mac / Home / This PC root reset,
  hover footer, Esc/Backspace or **Up** to go back, Ctrl+R /
  **Rescan**, Cancel while scanning, drag a folder onto the window
  to rescan it. Tiles fade/glide in as scan batches arrive.
- **Flat | 3D** toggle; the flat map is the liquid marble
  material (seeded procedural vein web, wavy surface, skin strip,
  glow rim, hero labels). GPUI 0.3.0 exposes no custom shaders, so
  the marble is a CPU/canvas approximation, not pixel-identical to
  upstream's Metal/Vulkan/D3D shader. 3D is a three-slab cutaway
  with drag-to-turn, vein tube, LEVEL labels and label chips,
  without upstream's animated stream shading or Replay/Pause.
- Search + filters scoped to the current folder: AND terms over path
  and category, category multi-select, minimum size, unchanged-for
  age, Matches-only map resizing, Reset.
- Sidebar panel with totals, drop gauge, estimate tube, category
  bars and bulk checklist; inspect card (title, category, path,
  serif size, age, remedy) with Open / Reveal / Copy Path; folder
  picker (Ctrl+O, Zenity on Linux), Home and Volumes.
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
  (branch, dirty, ahead/behind from cached refs — never fetches) plus
  an optional GitHub PR lookup via `gh` (read-only; merged/open/closed
  verdicts). Without `gh` or a GitHub origin it says so.
- Manual cleanup selection: Ctrl/Cmd-click personal files/folders on
  the map (standard home folders themselves are never selectable,
  their contents are), Delete arms, Delete again moves to Trash after
  whole-selection revalidation. Right-click a tile for
  Enter/Open/Reveal/Copy Path.
- Update check against this repo's GitHub releases (daily throttle,
  **Updates** button forces): banner with a release link when a newer
  version exists; offline failure is quiet. No in-app install.
- Volume free/total gauge in the header and Volumes list; volume
  navigation validates the kernel mount id on Linux.
- `leech-rs ROOT --time` prints scan statistics without a window, in the
  upstream output shape.
- `leech-rs ROOT --shot OUT.png [flat|3d]` writes a 1440x900 PNG
  of the full window layout without opening a window (CI uploads it
  as the `visual-proof` artifact, text in the bundled fonts).
- `leech-rs ROOT --render FROM TO [SPEED [EVERY [MODE]]]` writes
  2880×1800 BGRA frames to stdout at 60 fps (CPU rasterizer, no
  window/GPU), e.g. piped to `ffmpeg -f rawvideo -pix_fmt bgra
  -s 2880x1800 -r 60`. MODE is `flat`, `liquid` or `3d` (CPU
  approximations); no scripted scenes yet.

The full feature-by-feature contract, including everything still missing
(menu-bar helper, Homebrew update install, automatic updates), is in
[docs/PARITY.md](docs/PARITY.md). The measured Blood-vs-Rust comparison
plan for the final gate is in
[docs/COMPARISON-PLAN.md](docs/COMPARISON-PLAN.md).

## Install

Prebuilt binaries are on the
[releases page](https://github.com/turjaun985123/leech-rs/releases):

- **Linux x86_64 / arm64** — single-file executable. Needs glibc 2.39+
  (Ubuntu 24.04 or newer), a Vulkan driver, Wayland or X11, and the
  runtime libraries `libwayland-client0 libxkbcommon0
  libxkbcommon-x11-0 libvulkan1 libfontconfig1 libx11-xcb1 libxcb1
  libxcb-randr0 libxcb-xfixes0` (Debian/Ubuntu names).
  `chmod +x leech-rs-*-linux-*` and run it with a folder path.
- **macOS arm64** — unzip `Leech.app` into Applications. macOS 13+,
  Apple Silicon only. Not notarized: right-click → Open on first
  launch, or `xattr -dr com.apple.quarantine /Applications/Leech.app`.
- **Windows x64** — single `.exe`, Windows 10/11. Unsigned
  (SmartScreen: More info → Run anyway), needs the VC++ 2015–2022
  x64 runtime, and opens a console window beside the GUI. Sizes are
  logical file lengths, not space freed, and **Leech does not delete
  files on Windows** — review in File Explorer.

Verify downloads with `sha256sum -c SHA256SUMS`. Optional tools:
`gio` (Linux Trash), `git` (worktree checks), `gh` (GitHub PR check
and update check), Zenity (Linux folder picker).

## Run from source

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
smoke test on Linux; clippy/test/build on macOS; clippy/test/build/
smoke on Windows.
