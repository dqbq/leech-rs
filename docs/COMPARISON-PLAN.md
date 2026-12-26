# Final comparison plan — Blood Leech vs Rust Leech

The measurement plan for the final gate: upstream
[cyriltovena/leech](https://github.com/cyriltovena/leech) (Blood)
against this port (Rust + GPUI 0.3.0), on the same fixtures, with the
same commands, reporting the same numbers. **Plan only** — no results
are recorded here; results go in a dated report that names the exact
artifacts measured. Nothing in this plan is a claim about which is
faster, smaller or better; every metric below has a fairness caveat,
and the verdict reads them together.

## 0. Pin the artifacts first

Record before any run, in the report header:

| Field | Blood | Rust |
|---|---|---|
| Repo commit | | |
| Release tag / asset name | | |
| Asset SHA-256 | | |
| Binary SHA-256 (after unpack) | | |
| Build provenance (CI run URL) | | |
| Compiler / toolchain version | Blood x.y.z | rustc x.y.z |
| Target triple | | |
| Machine (CPU, RAM, storage, OS, filesystem) | same machine for both | |

Rules:

- Measure **release assets as users download them**, fresh-downloaded
  and hash-checked, not local build trees. If a platform has no
  release asset on one side, that platform row is "no asset", not a
  local-build substitute (a local build may be reported as a separate,
  labelled row).
- Both binaries run on the **same machine, same OS session, same
  fixture copy**, interleaved (see §3) so thermal/cache drift hits
  both sides.
- Record CPU flags (`lscpu`, `/proc/cpuinfo` flags): Blood requires
  x86-64-v3 on x86-64; if the machine lacks it, the Blood rows are
  "cannot run here", never silently skipped.

## 1. Shared fixtures

One fixture generator, run once per machine, producing identical
trees for both binaries. The generator is a script kept with the
report (spec below); both sides scan the same directory, never two
"equivalent" copies, except for cold-cache runs (§3).

### Generator spec

Deterministic: fixed names, fixed sizes, fixed seed for any
pseudo-random content. Sizes must be **real allocated bytes**
(`fallocate` or writing zeros), never sparse `truncate` — both
scanners count allocated blocks (`st_blocks * 512`) on Linux/macOS,
so sparse files would scan as ~0 and the fixture would lie. Verify
after generation with `du --block-size=1` per top-level entry and
record the manifest (path, logical size, allocated size) plus a
SHA-256 of the manifest in the report.

Each fixture contains, at minimum:

- Bloat of several kinds, each with its marker so classification is
  exercised, not just names: `node_modules/` beside `package.json`,
  `target/` beside `Cargo.toml`, `.venv/` with `pyvenv.cfg`, a
  `.cache/` tree, a `CACHEDIR.TAG` cache, build output (`.next/` or
  `dist/` beside `package.json`).
- Ordinary project trees: source files of mixed extensions
  (`.rs`, `.ts`, `.md`, `.json`), nested 6–10 deep.
- Loose large files at the root and inside folders, one per
  extension-colour family (`.mp4`, `.jpg`, `.mp3`, `.zip`, `.pdf`),
  each ≥ 1 MB so each earns its own treemap cell.
- Many small files (thousands, 1–64 KB) so the "small files"
  remainder cell and the 160-cell cap engage.
- Edge entries: a hard-linked pair (counted once), a directory
  symlink (not followed), an unreadable folder (`chmod 000`; skipped
  and noted if running as root), names with spaces and non-ASCII,
  an empty folder, zero-byte files.
- A `.git/` checkout with a linked worktree, so worktree counting
  and the never-bloat-git rule are exercised.

### Fixture sizes

| Fixture | Files (approx.) | Allocated size (approx.) | Purpose |
|---|---|---|---|
| S | ~200 | ~50 MB | startup, smoke, `--render` sanity |
| M | ~20,000 | ~2 GB | the headline scan comparison |
| L | ~200,000 | ~20 GB (or largest the disk allows) | scaling, memory peak |

State the actual generated counts/sizes in the report; the table is
the target, the manifest is the truth. If L does not fit, generate
the largest that does and say so — do not quietly shrink M.

## 2. Correctness gate before any timing

Timings are meaningless if the scans disagree. On each fixture, run
`--time` once per side and diff the totals first:

- files, nodes, private (denied), total bytes, bloat bytes/items,
  linked worktrees, and every per-kind line must match exactly, or
  every difference must be listed and explained (known semantic
  differences, e.g. APFS clone handling, go in the report as
  findings, not footnotes).
- `--render` frame bytes must be exact (§4) on both sides.

If totals diverge unexplained, stop: that is the result, and speed
numbers wait until it is understood.

## 3. Scan speed — `--time`

Command, identical shape both sides:

```sh
<binary> "$FIXTURE" --time
```

- **Warm cache:** 11 runs per side per fixture, interleaved
  ABBA-style (Blood, Rust, Rust, Blood, …) to cancel drift. Report
  **median** of the self-reported `read` ms and of wall time
  (`/usr/bin/time -v` elapsed), plus min and max. Median is the
  headline; min is reported because it approximates the
  no-interference floor, but never headlined alone.
- **Cold cache:** 5 runs per side. Either drop caches between runs
  (`sync; echo 3 > /proc/sys/vm/drop_caches`, needs root — record
  that it was done) or scan a fresh copy of the fixture per run
  (record copy method; the copy itself warms the destination, so
  prefer drop-caches and label fresh-copy results as
  "cold-ish"). Cold runs are reported separately, never averaged
  with warm.
- Record thread behaviour as observed (peak CPU % from
  `/usr/bin/time -v`): both scanners are parallel; a win bought with
  4× the threads is reported as such.
- `finish` ms is reported as-is; note what each side includes in it
  if the definitions differ.

## 4. Render throughput — `--render`

Command shape, identical both sides:

```sh
<binary> "$FIXTURE" --render 0 10 1 1 > /dev/null   # timed
<binary> "$FIXTURE" --render 0 10 1 1 | wc -c       # byte count
<binary> "$FIXTURE" --render 0 10 1 1 2>summary.txt >/dev/null
```

- **Frame count and bytes are exact, not sampled:** frames written
  must equal the count of `frame` in `0..TO*60` with
  `frame >= FROM*60` and `frame % EVERY == 0`, and bytes must equal
  `frames * 2880 * 1800 * 4`. Check at least these cases on fixture
  S: `0 1`, `0.5 2`, `0 10 1 6` (EVERY), `2 1` (empty range, zero
  frames, summary still printed), missing TO (usage, exit 2),
  nonexistent root (exit 1), closed pipe (`| head -c 100`, exit 5).
- **Timing:** 5 runs of `0 10` on fixture M to `/dev/null`, median
  wall time and frames/second; capture the stderr summary
  (`N cells, slowest frame on the CPU X µs, scan ended at Y s`) from
  each run and report median slowest-frame µs and the cell count.
  Cell counts will differ (different map chrome and inclusion area);
  report both, do not force them equal.
- **Semantic non-equivalence, stated in the report:** upstream
  renders the full window with the liquid shader and scripted
  actions, stepping every frame; the port renders flat CPU tiles of
  the map alone, rasterizing only written frames, with growth
  playback approximated from the scan duration. So this section
  compares *cost of producing the frame stream*, not identical
  pictures. Pixel-diffing is only a sanity check (e.g. final frame
  is non-blank, bloat is red), never a pass/fail gate.
- Writing to `/dev/null` vs a real file/ffmpeg: report which sink;
  at 2880×1800×4 ≈ 20.7 MB/frame and 60 fps the pipe itself
  (≈1.2 GB/s) can be the bottleneck, so also run `0 10 1 6` and
  note whether wall time scales with frames written or frames
  stepped — that distinguishes rasterizer cost from pipe cost.

## 5. Binary size

- Release asset size as downloaded, unpacked install size (binary
  plus any bundled libraries, notices, resources), and the main
  executable's size, per platform. `ls -l` numbers, plus `file` and
  `ldd`/`otool -L` output archived with the report.
- Note stripping and profile: the port builds with thin LTO and
  `codegen-units = 1`; record Blood's equivalent settings if known.
  A size comparison without the dependency story (§9) is incomplete:
  GPUI and its platform crates vs the Blood runtime and
  wgpu-native/clang heritage.

## 6. Lines of code

One tool, one method, both repos:

```sh
tokei --exclude '*.lock' --exclude 'target' --exclude 'site' <repo>
# or cloc with the equivalent exclusions; state which and its version
```

- Report code / comments / blanks separately, per language
  (`.blood` vs `.rs`), **tests counted separately from product
  code** (upstream `*_tests.blood`; port `#[cfg(test)]` modules —
  tokei cannot split those, so count test lines by a stated grep
  method and subtract).
- Exclusions, applied symmetrically: vendored code, generated code,
  lockfiles, docs/site, packaging scripts (reported as their own
  row if counted at all), binary assets.
- LOC is context, not a score: the port inherits GPUI as a
  dependency where Blood carries its own UI stack in-tree (and vice
  versa for anything the port hand-rolled). Say so next to the
  numbers.

## 7. Parity and tests

- Parity: recount `docs/PARITY.md` rows (DONE / PARTIAL / MISSING of
  total) at the measured commit, by the matrix's own rule — DONE
  needs CI evidence, GUI rows additionally a real-window verdict.
  Report the counts and link the matrix; do not re-grade rows for
  the comparison.
- Tests: count and result per side at the measured commit — port:
  `cargo test -- --list` count per platform from the CI run, plus
  the CI run URL and verdict; Blood: its test suites
  (`leech_tests.blood`, desktop/Linux suites) count and verdict from
  its CI. Note what the suites cover (engine logic vs GUI) rather
  than treating counts as interchangeable.
- Coverage percentages only if both sides produce them the same way;
  otherwise omit rather than compare unlike numbers.

## 8. Startup and memory

- **Startup:** `hyperfine --warmup 3 '<binary> --help'` (or
  `--time` on fixture S if `--help` is not comparable — upstream has
  no `--help`; use the smallest common command and say which), plus
  time-to-first-frame: `--render 0 0.0167` wall time on fixture S.
  Report median of ≥ 20 runs.
- **Memory peak:** `/usr/bin/time -v` "Maximum resident set size"
  for `--time` on M and L and `--render 0 10` on M, 3 runs each,
  report the max. Note that `--render` holds at least one
  20.7 MB frame buffer per side by construction.

## 9. Platforms, dependencies, licence

Skeleton to fill at measurement time:

| | Blood | Rust |
|---|---|---|
| Linux x86-64 | asset? / runs? | asset? / runs? |
| Linux arm64 | | |
| macOS arm64 | | |
| macOS x86-64 | | |
| Windows x86-64 | | |
| CPU floor | x86-64-v3 (AVX2 alone insufficient) | target-cpu of the release build |
| GUI stack | Blood UI + liquid (wgpu-native) | GPUI 0.3.0 + gpui_platform |
| Runtime deps on user machine | | |
| Build deps to reproduce | Blood + Clang (+ flake) | cargo/rustc (+ system libs for GPUI) |
| Licence | MIT | MIT |
| Third-party notices shipped | | |

"Runs" means the §2 correctness gate passed on that platform, not
merely that the binary starts. A platform row with no asset is a
finding, stated plainly.

## 10. Fairness caveats (print with the results)

- **Liquid vs flat:** upstream's `--render` draws the shader liquid
  surface, text and chrome; the port draws flat tiles. Slowest-frame
  µs are therefore not like-for-like work. If upstream falls back to
  flat tiles on the test machine (it prints so on Linux), record
  that — the comparison is then closer, and still not identical
  (chrome, text, scripted actions).
- **x86-64-v3:** Blood binaries assume it; the port's release build
  uses rustc's default target-cpu unless changed. Optionally add a
  third, labelled row: port rebuilt with
  `-C target-cpu=x86-64-v3`, same everything else. Never silently
  swap it in as "the" Rust number.
- **GPUI weight:** binary size, LOC and startup carry GPUI and its
  platform layer; Blood carries its own stack. Attribute, don't
  hide.
- **Scan definitions:** allocated blocks vs logical lengths (Windows
  differs), hard-link/clone dedupe, mount skipping, denied folders —
  §2 exists because a faster scan that counts less is not faster.
- **Cache and filesystem:** warm/cold separated (§3); filesystem
  type, block size and compression (btrfs/zstd, APFS) recorded;
  fixture on the same volume for both.
- **Parallelism and thermals:** thread counts and CPU % recorded;
  interleaving (§3) is mandatory, back-to-back blocks of one side
  are not evidence.
- **Pipe throughput** can cap `--render` wall time (§4); frames
  stepped vs written distinguishes it.

## 11. Report template

```markdown
# Blood vs Rust — <date>, <machine>
Artifacts: <§0 table>
Fixtures: <manifest hashes, actual counts/sizes>
Correctness gate: totals match? differences listed?
Scan (--time): warm median/min/max, cold median, per fixture
Render (--render): frame/byte exactness table, wall + slowest-frame
Binary size / LOC / parity / tests / startup / memory: <tables>
Platforms/deps/licence: <§9 filled>
Caveats that apply to these numbers: <from §10>
Verdict: per metric, with the caveat attached; no single winner
  declared from one number. Open gaps named.
```

The gate passes when the report exists with every section filled or
explicitly marked not-run with a reason — not when a particular side
wins a particular row.
