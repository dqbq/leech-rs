# Blood Leech vs Rust Leech — measured comparison

Final gate report, executed per [COMPARISON-PLAN.md](COMPARISON-PLAN.md).
Every number below comes from GitHub Actions CI; raw data is in the
`comparison-results` artifact (results.json, per-fixture `--time`
outputs, shots, side-by-side contact sheet).

- **Headline run:** [51970771784](https://github.com/turjaun985123/leech-rs/actions/runs/51970771784)
  (green, 18m25s) at port commit `a94fd1e`.
- **First run:** 51969836485 (green as a workflow, but Blood
  `--render` exited 3, no Vulkan adapter — see Render; fixed by
  giving Blood Mesa/llvmpipe from its own locked nixpkgs).
- **Machine:** ubuntu-24.04 runner, AMD EPYC 7763, 4 vCPU, 16 GB
  RAM, ext4, kernel 7.0.0-1020-azure, AVX2 yes / AVX-512 no
  (Blood x86-64-v3 floor satisfied).
- **Blood artifact:** cyriltovena/leech v0.1.10 @
  `83f89499af33a671d0af0fe3e1744570959763e8`, built in CI via its
  own Nix flake (sandboxed Determinate installer; `nix build`
  also ran `blood test`). Blood toolchain 0.0.23. Upstream ships
  **no Linux release asset** for v0.1.10, so the Linux Blood
  binary is a CI build from the release commit, labelled as such;
  release-asset sizes are tabled separately below.
- **Rust artifact:** this repo @ `a94fd1e` (v0.3.0 + comparison
  harness), `cargo build --locked --release`, rustc 1.101.0,
  thin LTO, codegen-units 1, mold linker. Stripped size equals
  the v0.3.0 release asset byte-for-byte in size (25,784,904 B).
- **Method:** same runner, same fixture copy, interleaved ABBA
  runs; warm = median of 11, cold = median of 5 with
  `sync; echo 3 > /proc/sys/vm/drop_caches` before each run
  (verified working). Wall + peak RSS + CPU% from
  `/usr/bin/time -v`; `read` ms is each binary's self-report
  (definitions differ: port `read` includes its finish-equivalent
  tree build, upstream splits read/finish — wall time is the
  comparable headline).

## Fixtures

Deterministic generator: `scripts/comparison/fixture.py` (real
allocated bytes via fallocate; bloat kinds with markers,
node_modules/target/.venv/.next/dist/.cache/CACHEDIR.TAG, loose
large files per extension family, hardlink pair, directory
symlink, private `chmod 000` folder, spaces + Bengali names,
empty/zero files, real git checkout + linked worktree).

| Fixture | Files on disk | Allocated |
|---|---|---|
| S | 220 | 70.9 MB |
| M | 19,870 | 2.09 GB |
| L | 199,870 | 2.68 GB |

Plan deviations, stated: L is 200k files but 2.7 GB, not the
plan's ~20 GB (runner disk); M matches the plan (~20k / ~2 GB).

## Correctness gate

`--time` totals compared field-by-field on all three fixtures.
**Everything matches exactly except one constant:** files,
private (1), total size text, bloat size/items (6), linked
worktrees (1), and every per-kind line (node_modules, Rust
builds, Web builds, Python envs, App caches — sizes and counts)
are identical on S, M and L. The single difference: **nodes —
Blood reports exactly one more than Rust on every fixture**
(S 197 vs 196, M/L 260 vs 259). Constant across scales, so it is
a fixed accounting difference in the shared core fixture (one
folder/file counted as a node by Blood and not by the port),
not a scaling divergence. Unexplained beyond that; listed as a
finding, not hidden. Timing below is therefore comparing scans
that count the same files and bytes.

## Scan speed (`--time`)

Median wall seconds (min–max), median self-reported read ms,
peak RSS (max of runs), median CPU% (warm).

| Fixture | Side | Warm wall | Warm read | Warm RSS | CPU% | Cold wall | Cold read | Cold RSS |
|---|---|---|---|---|---|---|---|---|
| S | Blood | 0.014 (0.011–0.014) | 4 ms | 10.7 MB | 100 | 0.073 | 9 ms | 10.3 MB |
| S | Rust | **0.007** (0.006–0.010) | 3 ms | **7.8 MB** | 150 | **0.034** | 13 ms | **7.4 MB** |
| M | Blood | **0.030** (0.028–0.033) | 20 ms | **12.2 MB** | 218 | 0.137 | 73 ms | 20.2 MB |
| M | Rust | 0.032 (0.031–0.033) | 26 ms | 13.2 MB | 223 | **0.110** | 89 ms | **13.0 MB** |
| L | Blood | **0.151** (0.149–0.153) | 142 ms | **20.3 MB** | 325 | **1.351** | 1177 ms | **20.3 MB** |
| L | Rust | 0.230 (0.219–0.237) | 209 ms | 58.2 MB | 245 | 1.474 | 1433 ms | 58.3 MB |

Reading: small tree — Rust ~2× faster wall (lower startup);
headline M — statistical tie warm (30 vs 32 ms), Rust faster
cold wall despite slower self-reported read (Blood pays more
outside its read window); large tree — **Blood 1.52× faster
warm and uses 2.9× less memory** (20 MB vs 58 MB at 200k
files), at higher CPU parallelism (325% vs 245% of 4 vCPU).
Cold L ranges overlap heavily (Blood 0.64–2.71 s, Rust
1.04–2.67 s); treat cold L as noisy, direction only.

## Render (`--render`, 2880×1800 BGRA, 20,736,000 B/frame)

Exactness on fixture S — **identical both sides**: `0 1` → 60
frames, `0.5 2` → 90, `0 10 1 6` → 100, `2 1` → 0 frames,
missing TO → exit 2, missing root → exit 1, all byte-exact
whole frames, non-blank. One divergence: closed pipe — Rust
exits 5 (upstream's documented code), Blood dies with SIGPIPE
(exit −13 in the harness) on Linux.

Timing on fixture M, median of 5 (3 for EVERY=6), sink /dev/null:

| Args | Side | Wall | Cells | Slowest frame (self) | Peak RSS |
|---|---|---|---|---|---|
| `0 10` (600 frames) | Blood | 122.71 s | 0 reported | 4.6 ms CPU | 211 MB |
| `0 10` (600 frames) | Rust | **6.77 s** | 153 | 239 ms CPU | **79 MB** |
| `0 10 1 6` (100 frames) | Blood | 20.70 s | 0 reported | 4.7 ms CPU | 211 MB |
| `0 10 1 6` (100 frames) | Rust | **1.41 s** | 153 | 244 ms CPU | **73 MB** |

Caveats that decide how to read this: Blood renders through
wgpu/Vulkan; on this runner the only adapter is Mesa llvmpipe
(software), so its 204 ms/frame is software-shader + readback
cost, **not** Metal/real-GPU performance — on a Mac GPU these
numbers would be unrecognizable. Blood also reports `0 cells`
on Linux flat fallback while still producing non-blank frames.
Rust rasterizes on CPU (no GPU at all) and only written frames
in material modes. So: on a GPU-less Linux box the port
produces the frame stream ~18× faster and with 2.7× less
memory; that is a statement about this environment, not about
upstream's intended macOS/Metal path, which is **unmeasured**
here. First run without a Vulkan ICD, Blood `--render` exited
3 (no adapter) while Rust rendered — the port has no GPU
dependency for render; Blood does.

## Startup

Median wall, interleaved: `--time` on S (20 runs) Blood
10.5 ms vs Rust **5.9 ms**. First frame `--render 0 0.0167`
(10 runs) Blood 253 ms (wgpu adapter init on llvmpipe) vs Rust
**31.9 ms**. Upstream has no `--help`/`--version`; the port has
`--help` and no `--version` (bare `--version` opens the GUI —
known wart).

## Binary size and dependencies

| | Blood v0.1.10 | Rust v0.3.0 |
|---|---|---|
| Linux x86-64 release asset | **none upstream** (macOS only) | 25,784,904 B single file |
| Linux arm64 release asset | none | 22,898,344 B |
| Windows x64 asset | none (preview build upstream) | 13,310,464 B exe |
| macOS universal tar.gz | 2,675,542 B (app tar.gz 3,786,342 B) | 7,992,482 B (zip 8,092,057 B) |
| Linux ELF (CI build) | 2,375,728 B stripped (`.leech-wrapped`; 1,103 B wrapper script) | 32,009,752 B unstripped / 25,784,904 B stripped |
| Runtime closure | nix closure 1,142,584,240 B (glibc 2.44, wgpu-native, wayland/xcb/xkbcommon/freetype/harfbuzz/fontconfig/dbus/vulkan-loader…) | 11 `ldd` lines (xcb, xkbcommon, libc/libm, libgcc) + Vulkan/Wayland/X11 at runtime; glibc floor 2.39 |
| Stale fork single-binary (v0.1.2, not current) | 12,135,729 B x86-64 / 11,323,281 B arm64, self-contained | — |
| Direct deps | 4 (toml, ui, ui.tokens, transfusion); package.lock 10 entries (excludes toolchain/native libs) | 4 direct (gpui, gpui_platform, ab_glyph, libc); Cargo.lock 646 packages (full GPUI tree) |
| Embedded assets | system fonts (New York/SF on macOS) | ~448 KB bundled OFL fonts (Source Serif 4, Inter, Noto Sans Bengali) inside the binary |

Blood's own ELF is 10.9× smaller than the port's stripped
binary; the port's single file is 2.12× the stale fork
single-binary and 2.99× upstream's macOS CLI tarball. GPUI is
the weight, stated plainly. Conversely the port needs no nix
closure and no GPU to render.

## Code and tests

| | Blood | Rust |
|---|---|---|
| Product LOC | 6,048 (.blood, 22 files total 8,092) | 21,186 (.rs, 24 files total 27,949) |
| Test LOC | 2,044 (3 `*_tests.blood` files) | 6,763 (`#[cfg(test)]` modules, brace-counted) |
| Test count | 86 (`^test ` grep; run inside `nix build` checkPhase) | 228 Linux / 225 macOS / 194 Windows (CI) |
| CI wall (green) | nix build incl. tests: part of 7m09s first comparison run | main CI ~2–3 min Linux/macOS cache-hit, Windows ~7 min |

Port is 3.5× the lines. Context, per plan: Blood carries its
own UI stack in-tree in those 6k lines and leans on the Blood
toolchain/stdlib; the port re-implements semantics explicitly
and inherits GPUI as a dependency instead. LOC is context, not
a score.

## Features and platforms

Parity matrix at measurement: **48 DONE / 37 PARTIAL /
0 MISSING of 85** ([PARITY.md](PARITY.md)); remaining PARTIALs
are named there — chiefly liquid/3D shader fidelity (GPUI 0.3
has no custom shaders; approximation), menu-bar as GPUI window
not NSStatusItem, updates without Sparkle/notarization,
interaction feel unverified on a real desktop, Windows GUI
unsigned/console subsystem. Visual proof: artifact shots
(flat/3D/review) + side-by-side contact sheet vs upstream
`docs/treemap.jpg`; layout/sidebar/typography read as the same
product, marble veins are procedural approximation, not shader
caustics — 7 VISUAL rows remain PARTIAL.

| | Blood | Rust |
|---|---|---|
| macOS | primary; Metal liquid/3D, menu bar, Transfusion updates, Homebrew | universal bundle, GPUI approximation, unsigned/not notarized |
| Linux | Nix-only upstream (no asset); Vulkan flat/liquid | single-file x86-64/arm64 assets, Wayland/X11, gio trash |
| Windows | preview | single exe asset, logical sizes, never deletes |
| CPU floor | x86-64-v3 | rustc default target-cpu |
| Install | brew / tarball (mac), nix run (Linux) | release asset, Homebrew tap, single binary |
| Licence | MIT | MIT (fonts OFL) |

## Verdict, per metric

- **Correctness:** equal, one constant node-count difference
  (+1 Blood) unexplained; all bytes/kinds/worktrees exact.
- **Scan, small/headline:** Rust faster on S, tie on M warm,
  Rust faster M cold wall.
- **Scan, large:** Blood wins — 1.52× faster warm at 200k
  files, 2.9× less RSS, more parallel CPU use.
- **Render on GPU-less Linux:** Rust wins decisively (18×
  frame-stream wall, no adapter needed); **unmeasured** on
  Metal/real GPU where Blood is designed to run.
- **Startup:** Rust faster (5.9 vs 10.5 ms `--time` S;
  32 vs 253 ms first frame here).
- **Size:** Blood wins — 2.4 MB ELF vs 25.8 MB stripped;
  macOS tarball 2.7 MB vs 8.0 MB. Port wins single-file Linux/
  Windows availability upstream doesn't ship.
- **Code:** Blood far more economical (6.0k vs 21.2k product
  lines); port has 2.7× the tests.
- **Features/visual:** upstream is the reference; port 48/85
  DONE, 37 PARTIAL, 0 MISSING — functional breadth close,
  shader/visual fidelity and macOS-native integration remain
  Blood's.
- **Unmeasured:** real-desktop GUI feel and Vega 7/RADV
  behaviour (user's verdict), macOS Metal liquid performance,
  Windows GUI, real trash/gh/brew flows, APFS clone behaviour
  under this fixture (Linux run), thermals beyond interleaving.

No single winner: Blood is smaller, leaner at scale, and the
visual/native reference; the Rust port is faster to start,
renders anywhere without a GPU, ships single-file Linux/Windows
binaries upstream doesn't, and matches scan accounting exactly
bar one node — at 3.5× the code and 10.9× the ELF.
