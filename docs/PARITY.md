# Parity matrix — Leech Rust/GPUI port vs upstream

Reference: [cyriltovena/leech](https://github.com/cyriltovena/leech)
v0.1.10, commit `83f8949` (Blood). Port: this repo, Rust + GPUI 0.3.0.

Status meanings: **DONE** = implemented and CI-proven in the port;
**PARTIAL** = a real subset works, named limits remain;
**MISSING** = not started. This matrix is the contract for later waves;
a row only moves to DONE with CI evidence, and the GUI rows additionally
need a real-window verdict on a desktop.

## CLI

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Scan a path argument | `leech ROOT` | DONE | `main.blood` |
| Default root | macOS `/` (This Mac), Linux home, Windows profile | PARTIAL — Linux home, Windows profile/SystemDrive; macOS default still home, This Mac button resets to `/` | `main.blood` |
| `--time` scan summary, no window | files/nodes/private/size/bloat/items, read+finish ms, worktrees, per-kind lines | DONE — real linked-worktree count | `main.blood` |
| Missing root error | `leech: ROOT does not exist`, exit 1 | DONE | `main.blood` |
| File as root | Windows: `leech: ROOT is not a folder`, exit 1; Unix: scan denied/empty, still runs | DONE | `main.blood` |
| `--render FROM TO …` BGRA frames to stdout | scripted visit recording | PARTIAL — CPU rasterizer, growth playback, 2880×1800 BGRA, flat/liquid/3d modes (liquid/3d are CPU approximations, no shader); no scripted actions | `shots.blood` |
| `--link-app` / `--unlink-app` / `--menu-bar` | macOS packaging helpers | MISSING | `main.blood`, `desktop.blood` |
| `--help` | — | DONE (port addition) | — |

## Scanning semantics

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Allocated-block sizes (Linux/macOS) | `st_blocks * 512` | DONE | `scan.blood` |
| Logical sizes on Windows | file lengths, with disclaimer line | DONE — logical lengths + disclaimer in `--time` and UI, Windows CI smoke asserts it | `windows.blood` |
| Mounted subdirectories skipped | statx mount-root + device change | DONE — device change + statx `STATX_ATTR_MOUNT_ROOT` (bind mounts) on Linux | `scan.blood` |
| Directory symlinks not followed | yes | DONE | `scan.blood` |
| Hard links / clones counted once | shared inode/clone-id dedupe | PARTIAL — hard links deduped, APFS clones not | `scan.blood`, `disk.blood` |
| Unreadable folders | counted "private", ancestors incomplete | DONE | `scan.blood`, `disk.blood` |
| Node/file counting | nodes = folders + files ≥1,000,000 bytes; files = every non-directory entry; folders contribute 0 bytes | DONE |
| Parallel scan, live drawing while scanning | batches merge into the map as they arrive | PARTIAL — partial snapshots + tile fade/glide flow animation (engine CI-tested; live feel unverified on a desktop) | `scan.blood`, `flow.blood` |
| Scan cancellation | menu-bar scan can cancel | PARTIAL — new scan/root change + Cancel button cancel the walk (engine CI-tested; button compile-only) | `app.blood` |
| Volume free/total space gauge | whole-drive capacity + available | DONE — statvfs gauge in header + Volumes, mount-id validated navigation | `main.blood` |
| Linux managed trees (Nix store, cargo registry/git, Flatpak, distro caches) | listed inspect-only, Trash disabled, enclosing caches protected | DONE — managed/protected classification, env-configured roots, canonical root, inspect-only items | `bloat.blood`, `linux_cleanup_tests.blood` |
| Cargo `build.target-dir` configured target | identified as Rust build, exact names | PARTIAL — declared child/parent target renames a cache-tagged item to Rust; upstream exact-name/Windows handle rules not ported | `cargo_target.blood` |
| CACHEDIR.TAG validity checks | tag file verified before trusting | DONE — 43-byte signature verified, regular file only | `scan.blood` |

## Bloat categories

| Feature | Upstream | Port | Source |
|---|---|---|---|
| 15 kinds with labels + remedies | node_modules, Rust/Web/Java/Flutter/CMake builds, Python envs, Go caches, Terraform, package downloads, Xcode, AI models, app caches, Trash, worktrees | DONE — labels/remedies in engine, remedy shown in inspector | `bloat.blood` |
| Marker-based rules (`package.json`, `Cargo.toml`, `pyvenv.cfg`, `pubspec.yaml`, Gradle/Maven/Podfile, `CMakeCache.txt`) | exact rule table | DONE | `bloat.blood` |
| Project-context gating (hidden/Library/app bundles) | `holds_projects` propagation | DONE | `bloat.blood` |
| Git checkout / bare repo never bloat | yes | DONE | `disk.blood` |
| Nested bloat counted once (topmost item) | yes | DONE | `disk.blood` |
| Per-kind byte/count sums, largest first | yes | DONE | `disk.blood` |
| Item age (touched = project or own newest) | age filter + labels | DONE — age filter + inspect/list labels | `disk.blood`, `app.blood` |
| Item removal at finish (checkout inside a cache, incomplete draining item) | dropped from suggestions; Trash/worktrees exempt | DONE | `disk.blood` |
| Root-boundary quirk (grandparent unknown below scan root) | location rules fail one level below root (e.g. scanning `~` misses `~/.Trash`) | DONE (same structure) | `disk.blood` |
| Protected folders (system, standard home folders, app bundles, checkouts, incomplete) | cleanup eligibility rules | DONE — `can_trash` + `personal_name` + identity revalidation + manual-selection rules | `bulk.blood`, `disk.blood` |

## Map / treemap

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Squarified treemap, area ∝ size | yes | DONE | `map.blood` |
| Cell inclusion (≤160 parts, ≥70 sq pt, `small files` rest cell) | yes | DONE | `map.blood` |
| Nested frames, single-child chain collapse | titled folder frames inside tiles | PARTIAL — nested titled frames + single-child chain collapse wired (layout engine CI-tested; GUI look unverified); matches-only keeps flat tiles | `map.blood` |
| Tile labels (name + size) | yes | DONE (large tiles only) | `look.blood` |
| Bloat tiles red | yes | DONE | `look.blood` |
| File-extension glass colors | video plum, image rose, audio violet, archive amber, document taupe | DONE — flat colors; liquid mode adds tinted glass gradient | `look.blood`, README |
| Liquid/glass material tiles | Metal (macOS), Vulkan (Linux), D3D12 (Windows), flat fallback | PARTIAL — liquid/glass approximation: gradient glass, wavy surface, skin strip, depth body, rim (GPUI 0.3.0 has no custom shaders/backdrop blur; no noise veins/caustics/bubbles, not pixel-identical) | `liquid.blood`, `direct3d.blood` |
| Hover: footer path+size, vein lighting | yes | PARTIAL — hover footer path+size wired, no vein lighting; feel unverified | `app.blood`, `look.blood` |
| Click folder title to inspect, double-click to enter | yes | PARTIAL — single-click inspect, double-click enter wired; feel unverified | `app.blood` |
| Escape clears selection / goes up | yes | DONE (Esc/Backspace go up) | `app.blood` |
| Breadcrumb / This Mac root reset | yes | PARTIAL — breadcrumb click-to-jump + This Mac/Home/This PC root reset wired; compile-only | `app.blood` |
| Rescan (⌘R) | yes | DONE (Ctrl+R + button) | `app.blood` |
| Folder picker (Ctrl+O, Zenity on Linux) | yes | PARTIAL — Zenity Linux, osascript macOS (start folder ignored by macOS impl), PowerShell FolderBrowserDialog Windows; compile-only | `desktop.blood` |
| Home / Volumes / This PC drive picker | yes | PARTIAL — Home + Volumes (mountinfo Linux, /Volumes macOS, drive roots Windows, This PC label); compile-only | `app.blood`, `desktop.blood` |
| Drag a folder onto the app | Windows/macOS | PARTIAL — GPUI ExternalPaths drop wired (dir rescans, file scans parent) + argv path; per-platform delivery unverified | `main.blood` |
| 3D view (layered cutaway, drag to turn, per-layer scale) | yes | PARTIAL — projected extruded layers, drag-to-turn ±0.5, 0.82s spread, labels; no animated stream/swirl shading, look unverified | `liquid.blood`, `map.blood` |
| Live scan animation / flow | tiles grow as batches arrive | PARTIAL — fade/glide tiles, liquid level spring + splash, spread animation (math CI-tested; feel unverified) | `flow.blood` |

## Search and filters

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Search by path or category | yes | DONE — AND terms over path + category label, scoped to current folder | `app.blood` |
| Category filters | yes | DONE — multi-select chips with counts (totals ignore mask, as upstream) | `app.blood` |
| Size and age filters | yes | DONE — Any/10 MB/100 MB/1 GB/5 GB, unchanged ≥ Any/1/3/6 mo/1 yr | `app.blood` |
| Matches only (map resizes to results) | yes | DONE — tiles weighted by matched bloat bytes | `app.blood` |

## Inspect and actions

| Feature | Upstream | Port | Source |
|---|---|---|
| Inspector sidebar (path, size, category, remedy, age) | yes | DONE — sidebar with upstream title rules | `look.blood` |
| Open in file manager (⌘O) | Finder/Explorer/xdg-open | PARTIAL — xdg-open / macOS `open` / explorer.exe wired, compile-only | `desktop.blood` |
| Reveal / Show parent | select in parent folder | PARTIAL — FileManager1 D-Bus via gdbus, xdg-open parent fallback, explorer.exe /select, on Windows; compile-only | `desktop.blood` |
| Copy Path (⌥⌘C) | yes | PARTIAL — GPUI clipboard wired, compile-only | `app.blood` |
| Context menu | macOS right-click | PARTIAL — right-click Enter/Open/Reveal/Copy Path wired, compile-only | `app.blood` |

## Cleanup

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Cleanup list with checkboxes, paging | yes | DONE — sort Largest/Oldest, paging | `bulk.blood`, `look.blood` |
| Multi-select across pages, combined size | yes | DONE | `bulk.blood` |
| Review screen, Back to edit, final confirmation | yes | DONE — review + Back + arm/confirm Trash | `bulk.blood` |
| Move to Trash (per-item success/failure, never empties) | macOS Trash, GIO Trash on Linux, none on Windows | PARTIAL — `gio trash` / `/usr/bin/trash`, whole-selection revalidation, per-item results; Windows never deletes ("Use File Explorer to review this folder."); real move unverified on a desktop | `bulk.blood`, `desktop.blood` |
| Manual selection (⌘-click files/folders, Delete key) | macOS All-files map | PARTIAL — Ctrl/Cmd-click + Delete arm/confirm wired (Unix-wide, upstream macOS-only); feel unverified | `bulk.blood` |
| Cleanup estimate in menu bar | burgundy/red/white meter | PARTIAL — in-window estimate tube (kept vs cleanup, free-of-total; Windows capacity-only); no menu-bar meter | `desktop.blood` |

## Git worktrees

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Linked worktree detection | `.git` file → gitdir | DONE — scan detection, Tree items, trees filter mode, `--time` count | `worktrees.blood` |
| Local checks (cached remote info) | branch, dirty, ahead/behind | PARTIAL — local check engine + inspect button; real-repo run unverified on a desktop | `worktrees.blood` |
| Optional GitHub check via `gh` | commit + PR lookup | PARTIAL — slug/PR/verdict engine fake-tested, wired to inspect button; real `gh` run unverified | `worktrees.blood` |
| Inspection only (no fetch/push/remove) | yes | DONE — worktrees review-only, git no-lazy-fetch/no hooks, `gh` read-only API | README |

## Updates and desktop integration

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Check for Updates panel (GitHub release + notes) | macOS, via Transfusion | PARTIAL — checks this repo's releases via `gh`/`curl`, daily throttle, banner + release link; no in-app install | `updates.blood` |
| Homebrew-verified Install Update | formula/cask match checks | MISSING | `updates.blood` |
| Automatic updates when idle, restart flow | yes | MISSING | `updates.blood` |
| Menu bar helper (free space, scan now, estimate, start at login) | macOS | MISSING | `desktop.blood` |
| App bundle / Homebrew formula + cask | macOS | PARTIAL — release workflow builds unsigned arm64 `Leech.app` zip; no Homebrew, not notarized | `scripts/package-macos.sh` |
| Single-file Linux binary release | fork PR cyriltovena/leech#52 | DONE — v0.1.0 release, one executable per arch (glibc 2.39 floor, fresh-download SHA256 verified) | — |
| Windows preview build | Blood IR + PowerShell link | PARTIAL — windows-latest CI + single-exe release asset, logical sizes, reparse/offline skips; GUI unverified, console subsystem kept, picker approximated | `windows.blood`, `direct3d.blood` |

## Platform / build

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Linux build + test in CI | Nix flake | DONE (cargo, ubuntu-24.04) | `flake.nix` |
| macOS build + test in CI | Xcode/Metal | DONE (cargo, runtime_shaders) — window unverified | `package.blood` |
| Windows build in CI | windows-2025 job | DONE — windows-latest clippy/test/release/CLI smoke, own rust-cache key | `.github/workflows/windows.yml` |
| Test suite | `blood test` (1,761-line suite + desktop/Linux suites) | PARTIAL — engine unit tests for scan/classify/treemap/format | `leech_tests.blood` |

## Visual fidelity

Added in the Wave 5 redirect: the earlier rows measured
behaviour, not look — the window was slate-blue with a toolbar
where upstream is near-black/bone/blood with a right panel.
These rows score the rebuild against the upstream reference
screenshots (`docs/treemap.jpg`, `docs/leech.png`,
`docs/review.jpg`) and `look.blood` tokens. Proof is the CI
`visual-proof` artifact: `--shot` renders the full 1440x900
window layout headless (flat + 3D) from a screenshot-shaped
fixture; the upstream screenshots are not committed. Every row
stays PARTIAL until a human compares the artifact and a real
window side by side — green CI does not prove the look.

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Layout / header | drop logo + serif wordmark, breadcrumb pills, search pill, Flat\|3D\|Rescan, All files\|Matches only, 340pt right panel, footer hint + files-in-seconds | PARTIAL — layout/tokens rebuilt to `look.blood` proportions (PAD 16, TOP 100, FOOT 40, PANEL 340); navigation pills (Volumes/Home/Folder…/Cleanup) are extra vs macOS reference; real-window verdict owed | `look.blood` |
| Sidebar panel | N folders to review, serif total, drop gauge, tube, Cleanup\|Worktrees, size/age segmented pills, category proportion bars, bulk checklist / largest files | PARTIAL — all wired to real filter/selection state; category bars are gradient rects (no liquid bar shader), checklist page size is height-derived, inspect card replaces the list as upstream | `look.blood` |
| Tiles / marble texture | rounded nested frames, liquid marble veins, red bloat marble + glow rim + top light, muted extension marble, hero label | PARTIAL — deterministic seeded value-noise contour veins (per-pixel in `--shot`/`--render` liquid, stroke polylines in GPUI canvas); approximation of the shader caustic web, not pixel-identical, no bubbles/refraction | `liquid.blood`, `look.blood` |
| Typography | New York serif wordmark/total/hero sizes, system sans UI | PARTIAL — bundled custom OFL fonts embedded in the binary: Source Serif 4 Display (New York stand-in) + Inter Regular/Medium/SemiBold, registered in GPUI and rasterized by ab_glyph in `--shot`/`--render` (stroke font deleted); not the Apple faces themselves, subset to Latin+UI punctuation, real-window typography unverified | `look.blood` |
| 3D layers + vein | 3 isometric slabs, detail frames per layer, red branch, vein tube with funnel, LEVEL labels, label chips, footer pills | PARTIAL — 3 slabs capped from detail depth, chips/LEVEL/vein tube painted, File detail + 1 GB+ footer pills wired; no Replay/Pause (no replay clock), no animated stream shading, layer roots are depth layers not the navigation chain | `flow.blood`, `look.blood` |
| Review screen | map + Review cleanup panel, items, Back + red Move N items to Trash | PARTIAL — panel rebuilt to reference with arm/confirm; selected tiles are not bone-outlined on the map yet | `look.blood` |
| Drop logo / gauge | drawn blood drop, gauge liquid level = cleanup share with wavy surface | PARTIAL — parametric drop outline, gradient + highlight, wavy gauge surface; no shader swirl inside the drop | `look.blood`, `flow.blood` |

## Wave counts

78 behaviour rows: wave 1 **26 DONE, 10 PARTIAL, 42 MISSING** →
wave 2 **36 DONE, 14 PARTIAL, 28 MISSING** → wave 3
**40 DONE, 18 PARTIAL, 20 MISSING** → wave 4
**43 DONE, 22 PARTIAL, 13 MISSING** → wave 5
**45 DONE, 29 PARTIAL, 4 MISSING**. The visual-fidelity section
adds 7 PARTIAL rows the earlier counts never measured:
**85 rows total, 45 DONE, 36 PARTIAL, 4 MISSING**.
Recount when rows move.
