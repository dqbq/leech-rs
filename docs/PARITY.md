# Parity matrix — Leech Rust/GPUI port vs upstream

Reference: [cyriltovena/leech](https://github.com/cyriltovena/leech)
v0.1.10, commit `83f8949` (Blood). Port: this repo, Rust + GPUI 0.3.0.

Status meanings: **DONE** = implemented and CI-proven in the port;
**PARTIAL** = a real subset works, named limits remain;
**MISSING** = not started. This matrix is the contract for later waves;
a row only moves to DONE with CI evidence, and the GUI rows additionally
need a real-window verdict on a desktop.

Wave 6–8 evidence (version 0.3.0): CI 51959210205 Linux+Windows
green; 51962346863 all-OS green (tests 228 Linux / 225 macOS /
194 Windows; APFS clone fixture
`apfs_clones_count_once_and_protect_the_folder` passed on the
macOS runner); 51964605829 Linux+Windows green incl. Xvfb +
llvmpipe real-window smoke (`window-proof` artifact: GPUI window
opens, maps, paints; fake zenity/gdbus/gio/gh on PATH) and
visual-proof shots flat/3d/review/updates/menu-bar. That proves
paint, not desktop feel; the real-desktop verdict is the user's.

## CLI

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Scan a path argument | `leech ROOT` | DONE | `main.blood` |
| Default root | macOS `/` (This Mac), Linux home, Windows profile | DONE — macOS no-arg is This Mac (`/` displayed, `/System/Volumes/Data` walked), Linux home, Windows profile/SystemDrive; pure rule unit-tested, macOS CI verdict pending (see header) | `main.blood` |
| `--time` scan summary, no window | files/nodes/private/size/bloat/items, read+finish ms, worktrees, per-kind lines | DONE — real linked-worktree count | `main.blood` |
| Missing root error | `leech: ROOT does not exist`, exit 1 | DONE | `main.blood` |
| File as root | Windows: `leech: ROOT is not a folder`, exit 1; Unix: scan denied/empty, still runs | DONE | `main.blood` |
| `--render FROM TO …` BGRA frames to stdout | scripted visit recording | PARTIAL — scripted visit ported (default/intro/flow, scan playback, category/size/layout/search/pick/locate/worktrees, hover trace, review, 3D turn) over the full-window layout at 2880×1800 BGRA, plus flat/liquid/3d material modes; exact gap: sidebar totals/category bars under script overlays are unfiltered focus totals, matches-only does not re-lay the map, cutaway turn/spread and liquid splash are state-tracked but not painted, playback replays scan snapshots not the per-batch tape (`src/engine/visit.rs` header) | `shots.blood` |
| `--link-app` / `--unlink-app` / `--menu-bar` (+ `--menu-scan`) | macOS packaging helpers | PARTIAL — exact-single-arg flags; link/unlink round-trip with foreign-link protection, menu panel + singleton flock + summary plist, CI helper smoke on macOS job; panel is a GPUI window, not `NSStatusItem`+`NSPopover` (GPUI 0.3 has no verified status-item API), Start at login writes the user LaunchAgent instead of ServiceManagement registration | `main.blood`, `desktop.blood` |
| `--help` | — | DONE (port addition) | — |

## Scanning semantics

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Allocated-block sizes (Linux/macOS) | `st_blocks * 512` | DONE | `scan.blood` |
| Logical sizes on Windows | file lengths, with disclaimer line | DONE — logical lengths + disclaimer in `--time` and UI, Windows CI smoke asserts it | `windows.blood` |
| Mounted subdirectories skipped | statx mount-root + device change | DONE — device change + statx `STATX_ATTR_MOUNT_ROOT` (bind mounts) on Linux | `scan.blood` |
| Directory symlinks not followed | yes | DONE | `scan.blood` |
| Hard links / clones counted once | shared inode/clone-id dedupe | DONE — hard links deduped everywhere; macOS APFS clones deduped on `(device, clone_id)` via `getattrlistbulk`, clone-containing folders protected; decoder unit-tested everywhere and a real `clonefile` fixture counts once on macOS CI (51962346863) | `scan.blood`, `disk.blood` |
| Unreadable folders | counted "private", ancestors incomplete | DONE | `scan.blood`, `disk.blood` |
| Node/file counting | nodes = folders + files ≥1,000,000 bytes; files = every non-directory entry; folders contribute 0 bytes | DONE |
| Parallel scan, live drawing while scanning | batches merge into the map as they arrive | PARTIAL — partial snapshots + tile fade/glide flow animation (engine CI-tested; Xvfb window smoke proves paint, live feel unverified on a desktop) | `scan.blood`, `flow.blood` |
| Scan cancellation | menu-bar scan can cancel | PARTIAL — new scan/root change + Cancel button cancel the walk (engine CI-tested; button compile-only) | `app.blood` |
| Volume free/total space gauge | whole-drive capacity + available | DONE — statvfs gauge in header + Volumes, mount-id validated navigation | `main.blood` |
| Linux managed trees (Nix store, cargo registry/git, Flatpak, distro caches) | listed inspect-only, Trash disabled, enclosing caches protected | DONE — managed/protected classification, env-configured roots, canonical root, inspect-only items | `bloat.blood`, `linux_cleanup_tests.blood` |
| Cargo `build.target-dir` configured target | identified as Rust build, exact names | DONE — upstream Windows rules ported exact: `.cargo` enumeration, legacy `config` beats `config.toml`, 1..=16384-byte cap, case-insensitive proof before alias trust, declared target only compared with inventoried items, rename needs handle-validated CACHEDIR.TAG; Unix renames nothing, as upstream; Windows CI green (51961878277) | `cargo_target.blood` |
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
| Hover: footer path+size, vein lighting | yes | PARTIAL — hover footer path+size + vein lighting wired (wave 7 UI); feel unverified on a desktop | `app.blood`, `look.blood` |
| Click folder title to inspect, double-click to enter | yes | PARTIAL — single-click inspect, double-click enter wired; feel unverified | `app.blood` |
| Escape clears selection / goes up | yes | DONE (Esc/Backspace go up) | `app.blood` |
| Breadcrumb / This Mac root reset | yes | PARTIAL — breadcrumb click-to-jump + This Mac/Home/This PC root reset wired; compile-only | `app.blood` |
| Rescan (⌘R) | yes | DONE (Ctrl+R + button) | `app.blood` |
| Folder picker (Ctrl+O, Zenity on Linux) | yes | PARTIAL — Zenity Linux, osascript macOS (start folder ignored by macOS impl), PowerShell FolderBrowserDialog Windows; no headless entry point reaches the picker, so CI cannot drive it with a fake `zenity` — argv is code-reviewed + compile-only, real dialog unverified | `desktop.blood` |
| Home / Volumes / This PC drive picker | yes | PARTIAL — Home + Volumes (mountinfo Linux, /Volumes macOS, drive roots Windows, This PC label); compile-only | `app.blood`, `desktop.blood` |
| Drag a folder onto the app | Windows/macOS | PARTIAL — GPUI ExternalPaths drop wired (dir rescans, file scans parent) + argv path; per-platform delivery unverified | `main.blood` |
| 3D view (layered cutaway, drag to turn, per-layer scale) | yes | PARTIAL — nav-chain layers, drag-to-turn, replay clock with Replay/Pause, vein tube + stream anchor, LEVEL labels; no shader stream/swirl shading (GPUI 0.3, no custom shaders), look unverified | `liquid.blood`, `map.blood` |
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
| Reveal / Show parent | select in parent folder | PARTIAL — FileManager1 D-Bus via gdbus, xdg-open parent fallback, explorer.exe /select, on Windows; same headless blocker as the picker (no CLI/GUI-automation route to a fake `gdbus`), GVariant quoting unit-tested, real reveal unverified | `desktop.blood` |
| Copy Path (⌥⌘C) | yes | PARTIAL — GPUI clipboard wired, compile-only | `app.blood` |
| Context menu | macOS right-click | PARTIAL — right-click Enter/Open/Reveal/Copy Path wired, compile-only | `app.blood` |

## Cleanup

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Cleanup list with checkboxes, paging | yes | DONE — sort Largest/Oldest, paging | `bulk.blood`, `look.blood` |
| Multi-select across pages, combined size | yes | DONE | `bulk.blood` |
| Review screen, Back to edit, final confirmation | yes | DONE — review + Back + arm/confirm Trash | `bulk.blood` |
| Move to Trash (per-item success/failure, never empties) | macOS Trash, GIO Trash on Linux, none on Windows | PARTIAL — `gio trash` / `/usr/bin/trash`, whole-selection revalidation, per-item results, backend fake-tested in engine tests; Windows never deletes ("Use File Explorer to review this folder."); no headless route drives a real/fake `gio` end to end, real move unverified on a desktop | `bulk.blood`, `desktop.blood` |
| Manual selection (⌘-click files/folders, Delete key) | macOS All-files map | PARTIAL — Ctrl/Cmd-click + Delete arm/confirm wired (Unix-wide, upstream macOS-only); feel unverified | `bulk.blood` |
| Cleanup estimate in menu bar | burgundy/red/white meter | PARTIAL — in-window estimate tube + menu-panel meter (burgundy/red/white fractions from the stored This Mac summary); no status-item meter, panel is a window (see menu-bar row) | `desktop.blood` |

## Git worktrees

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Linked worktree detection | `.git` file → gitdir | DONE — scan detection, Tree items, trees filter mode, `--time` count | `worktrees.blood` |
| Local checks (cached remote info) | branch, dirty, ahead/behind | PARTIAL — local check engine + inspect button; real-repo run unverified on a desktop | `worktrees.blood` |
| Optional GitHub check via `gh` | commit + PR lookup | PARTIAL — slug/PR/verdict engine fake-tested (fake git/gh fixtures), wired to inspect button; no headless entry point runs the check, real `gh` run unverified | `worktrees.blood` |
| Inspection only (no fetch/push/remove) | yes | DONE — worktrees review-only, git no-lazy-fetch/no hooks, `gh` read-only API | README |

## Updates and desktop integration

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Check for Updates panel (GitHub release + notes) | macOS, via Transfusion | PARTIAL — full Transfusion-shaped state machine + panel overlay (verbatim heading/detail/notes/command strings, error taxonomy incl. rate-limit, cancel rules) over `gh`/`curl` release fetch; Direct installs have no Sparkle provider, so their install cannot complete (Homebrew installs can) | `updates.blood` |
| Homebrew-verified Install Update | formula/cask match checks | PARTIAL — installation classified from executable path, `brew info --json=v2` probed only when a newer release exists, `brew upgrade [--cask]` install argv, formula + cask in `packaging/homebrew/`; tap (`turjaun985123/homebrew-tap`) not yet published and no real `brew upgrade` run verified, 0.3.0 checksums are marked placeholders until the release exists | `updates.blood` |
| Automatic updates when idle, restart flow | yes | PARTIAL — opt-in policy ported (default off, opt-out cancels pending check, busy defers install, cancel during installing refused, single-use/vetoable/expirable quit request, 24h throttle) and wired to the panel; idle install/restart completion unverified on a desktop and Direct installs lack a provider (above) | `updates.blood` |
| Menu bar helper (free space, scan now, estimate, start at login) | macOS | PARTIAL — 346×344 panel with free-space meter, cleanup estimate, Scan now (`--menu-scan` child), Review in Leech, Start at login, Quit; singleton flock, 60s refresh, summary plist; exact gaps: GPUI window instead of `NSStatusItem`+`NSPopover` (no status-item drop icon/free-space label, no popover anchoring, no wake refresh), login via user LaunchAgent not ServiceManagement | `desktop.blood` |
| App bundle / Homebrew formula + cask | macOS | PARTIAL — release workflow builds universal (x86_64+arm64 lipo) `Leech.app` zip + CLI tarball, generated drop icon (`packaging/macos/make_icon.py` + `iconutil`), integer `CFBundleVersion`, bundled menu LaunchAgent, ad-hoc codesign verified in CI; formula + cask ready in `packaging/homebrew/` but tap unpublished, not Developer ID signed or notarized (Gatekeeper first-launch block remains), x86_64 slice structurally verified only (no Rosetta run) | `scripts/package-macos.sh` |
| Single-file Linux binary release | fork PR cyriltovena/leech#52 | DONE — v0.1.0 release, one executable per arch (glibc 2.39 floor, fresh-download SHA256 verified) | — |
| Windows preview build | Blood IR + PowerShell link | PARTIAL — windows-latest CI + single-exe release asset, logical sizes, reparse/offline skips; GUI unverified, console subsystem kept, picker approximated | `windows.blood`, `direct3d.blood` |

## Platform / build

| Feature | Upstream | Port | Source |
|---|---|---|---|
| Linux build + test in CI | Nix flake | DONE (cargo, ubuntu-24.04) | `flake.nix` |
| macOS build + test in CI | Xcode/Metal | DONE (cargo, runtime_shaders) — window unverified | `package.blood` |
| Windows build in CI | windows-2025 job | DONE — windows-latest clippy/test/release/CLI smoke, own rust-cache key | `.github/workflows/windows.yml` |
| Test suite | `blood test` (1,761-line suite + desktop/Linux suites) | PARTIAL — 228 Linux / 225 macOS / 194 Windows unit tests (scan/classify/treemap/format/filter/inspect/cleanup/cargo/worktrees/trash/render/material/flow/menu-summary/updates/visit/platform/volumes/fonts) + CLI/render/shot/window/helper smokes; upstream suite not ported line-for-line, GUI interaction untested | `leech_tests.blood` |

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
| Typography | New York serif wordmark/total/hero sizes, system sans UI | PARTIAL — bundled custom OFL fonts embedded in the binary: Source Serif 4 Display (New York stand-in) + Inter Regular/Medium/SemiBold, registered in GPUI and rasterized by ab_glyph in `--shot`/`--render` (stroke font deleted); not the Apple faces themselves, Bengali block routed to bundled Noto Sans Bengali Regular/SemiBold (folder names, window + shot/render, unit-tested); still Latin+Bengali subsets, other scripts fall back, real-window typography unverified | `look.blood` |
| 3D layers + vein | 3 isometric slabs, detail frames per layer, red branch, vein tube with funnel, LEVEL labels, label chips, footer pills | PARTIAL — nav-chain layers with per-layer LEVEL labels, chips/vein tube painted, Replay/Pause replay clock wired, File detail + 1 GB+ footer pills; no animated shader stream shading, human compare owed | `flow.blood`, `look.blood` |
| Review screen | map + Review cleanup panel, items, Back + red Move N items to Trash | PARTIAL — panel rebuilt to reference with arm/confirm and bone-outlined selected tiles on the map (`--shot review`); human compare owed | `look.blood` |
| Drop logo / gauge | drawn blood drop, gauge liquid level = cleanup share with wavy surface | PARTIAL — parametric drop outline, gradient + highlight, wavy gauge surface, generated app icon from the same outline; no shader swirl inside the drop, no status-item drop icon | `look.blood`, `flow.blood` |

## Wave counts

78 behaviour rows: wave 1 **26 DONE, 10 PARTIAL, 42 MISSING** →
wave 2 **36 DONE, 14 PARTIAL, 28 MISSING** → wave 3
**40 DONE, 18 PARTIAL, 20 MISSING** → wave 4
**43 DONE, 22 PARTIAL, 13 MISSING** → wave 5
**45 DONE, 29 PARTIAL, 4 MISSING**. The visual-fidelity section
adds 7 PARTIAL rows the earlier counts never measured:
85 rows total, 45 DONE, 36 PARTIAL, 4 MISSING.

Waves 6–7 (menu bar + link-app, updates/Homebrew, Bengali, APFS
clones, cargo-exact, scripted visit, UI wiring) move the four
MISSING rows to PARTIAL and two PARTIAL rows (default root, cargo
configured target) to DONE: **85 rows total, 48 DONE, 37 PARTIAL,
0 MISSING** at 0.3.0 packaging. Every remaining PARTIAL names its
exact blocker in its row: GPUI 0.3 platform limits (no custom
shaders, no verified status-item API), unpublished Homebrew tap /
no Sparkle provider, no headless route to the desktop-tool paths,
or a real-desktop/real-Mac verdict still owed. Zero MISSING is not
1:1 — the PARTIAL rows are the remaining distance. Recount when
rows move.
