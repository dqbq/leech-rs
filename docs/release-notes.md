First release of the Rust + GPUI port of
[cyriltovena/leech](https://github.com/cyriltovena/leech) (Blood original,
MIT). Wave 4 status: **42 DONE / 23 PARTIAL / 13 MISSING of 78** parity
rows — not 1:1 yet. See `docs/PARITY.md` at this tag.

What works: parallel scan with upstream semantics (allocated blocks,
mounts/bind-mounts skipped, hard links once, private folders), all 15
bloat categories, treemap with search/filters/inspect, cleanup list +
review + Move to Trash with revalidation, manual Ctrl/Cmd-click
selection, Linux managed-tree protection, linked-worktree detection with
local + GitHub (`gh`) checks, volume gauge, update check against this
repo, `--time` statistics and `--render` BGRA frames (CPU flat tiles).

Honest limits: the real-window GUI on a physical desktop (Wayland/X11 +
Vulkan on Linux, macOS) is **unverified** — CI proves build, tests and
CLI/render smoke on Linux + macOS only. No liquid/3D view, no menu-bar
helper, no Windows build, no in-app update install. Linux binaries need
glibc 2.39+ (Ubuntu 24.04+). The macOS app is ad-hoc signed only, not
notarized.

**Check each path before you move it.** Cleanup candidates are matched
by name; a match can still contain files you need. Nothing is ever
emptied — moves go to Trash.
