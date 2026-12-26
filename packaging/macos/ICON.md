# macOS icon

The app icon is generated in CI, not committed as a binary.
`packaging/macos/make_icon.py` (Python 3 stdlib only, no PIL)
rasterizes the same blood drop the app paints — the cubic-Bezier
outline of `drop_outline` in `src/engine/material.rs` with the wine
gradient of `paint_drop` in `src/engine/render.rs` — on the
near-black rounded square of the window background, and writes the
full `.iconset` (16–512pt, @1x/@2x) from a 2048px supersampled
master. The release workflow then runs `iconutil -c icns` on the
macOS runner, copies `Leech.icns` into `Leech.app/Contents/Resources`
before codesigning, and `Info.plist` names it via
`CFBundleIconFile = Leech`.

Limits, stated plainly:

- This is a procedural stand-in drawn from the port's own drop
  geometry, not upstream's `packaging/Leech.svg` artwork and not a
  shader render: no caustic veins, bubbles or refraction inside the
  drop. If the maintainer wants the exact upstream mark, replace
  the rasterizer's drawing with that SVG rendered at the same sizes;
  the workflow shape does not change.
- There is still no status-item drop icon: GPUI 0.3 has no verified
  status-item API in this port, so the menu-bar panel is a small
  window showing the serif "Leech" wordmark (see `src/menu_bar.rs`
  and `docs/PARITY.md`).
- CI proves the `.icns` is built, bundled and signed; how it looks
  in Finder/Dock/Spotlight at Retina sizes needs a real Mac.
