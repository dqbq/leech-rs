# Deep audit — leech-rs vs Blood Leech (2026-12-28)

User order: "find bugs and vulnerabilities, its still not like what blood
leech does, deep analysis everything point to point and line by line file
by file function by function."

Method: six audit lanes read both implementations function by function
(scan/disk/bloat/cargo; trash/cleanup/filter/inspect; worktrees/updates;
map/render/flow; UI/visual vs screenshots; platform/main/security).
Reference: cyriltovena/leech v0.1.10 `83f8949` (8,092 lines Blood).
Rust at audit start: v0.3.1, 28,119 lines.

## Findings: 167 total

| Lane | Scope | Findings |
|---|---|---|
| A | scan/visit/classify/cargo/format | 30 |
| B | trash/cleanup/filter/inspect | 23 |
| C | worktrees/updates/menu summary | 30 |
| D | frames/treemap/flow/render/material | 30 |
| E | UI/visual/interaction vs screenshots | 26 |
| F | platform/main/workflows/packaging | 28 |

Critical (4, all lane E): GPUI vessel ≠ shader vessel (E1), halo gutted
(E2), inspect card had no Move to Trash (E12), manual selection had no
review panel (E13). The proof shots were the CPU rasterizer, not the
shipped GPUI window — the main cause of "not like Blood Leech".

Top high findings: batch trash TOCTOU (B1), zero-identity file
resurrection defeating clone/dataless protection (B2), Sparkle/Direct
update fiction auto-armed (C11), Open executing arbitrary files (F1),
unpinned GitHub actions (F21), silent scan incompleteness (A2),
unbounded scan threads (A3), age/touched semantics (A4/B12),
matches-only weighting absent from frame layout (D1), frame-relative
tile glide lost (D9), 3D detail-as-layout (D12), invented Cleanup
full-screen view (E14), fake search field (E16).

## Fix wave (v0.4.0)

Six fix lanes, disjoint file ownership, integrated in one push.
Fixed or substantially addressed: B1 B2 B5 B7 B10 B12 B14 B15 B16 B18;
C2–C6 C8 C11–C17 C21 C24 C26–C28; D1–D8 D11 D15–D17 D20–D25 D27;
E1–E6 E8–E26 (visual approximations remain where GPUI has no shaders);
F1–F4 F6 F7 F12 F14–F16 F19 F21 F22 F24 F25; A2–A14 A17 A19 A20
A25 A26 and A1 partially (small-file aggregation deferred: treemap and
manual cleanup read loose files; documented at the push site).

Documented limits (not fake-fixed): GPUI 0.3 has no custom shaders,
backdrop blur or status-item API, so liquid/3D/menu-bar remain
approximations; OFL fonts are not Apple faces; macOS notarization and
Windows signing need paid credentials; real-desktop behaviour
(trash/gh/brew/drag/hover on the user's Vega 7) is unverified until
the user runs it. Remaining low findings are listed in the lane
reports summarised in the v0.4.0 release notes.

## Security highlights after fix

- Trash: per-item revalidation immediately before each move; zero
  identity refused; dataless refused on macOS.
- Commands: absolute tool paths, `--` separators, dirs-only Open,
  GitHub-URL allowlist, GIT_*/HOMEBREW_*/GH_HOST env scrubbing,
  repo-config neutralisation, output caps, process-group timeout kill.
- Updates: Direct manual-only (no fake Sparkle), Homebrew receipt
  anchoring + re-probe before upgrade, strict release JSON, pinned
  gh host, https-only curl.
- Supply chain: all actions SHA-pinned, toolchain pinned, dependabot,
  blocking cargo-audit job, release version hard-checked, no clobber.

## Final state (2026-12-28)

CI green on Linux/macOS/Windows + cargo audit (run 52244585268). Tests:
293 Linux / 289 macOS / 247 Windows (was 230/227/196). Fix rounds:
52235338343, 52235830011, 52236776946, 52236984010, 52238273289,
52239875446, 52241390268, 52243520941 (red, each read before fixing),
52244585268 green.

Visual proof (run 52244585268): shot-flat marble now carries caustic
ridges/depth clouds; real GPUI window still paints a smooth gradient with
vein polylines — GPUI 0.3 has no shaders, this remains the largest visual
gap (E1 partial). Tube caption and drop clipping fixed in the real window.

Released as v0.4.0 (behaviour changes large: trash revalidation, dirs-only
Open, Direct update manual-only, strict CLI, bounded scan pool).
