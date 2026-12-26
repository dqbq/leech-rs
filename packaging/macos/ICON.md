# macOS icon status

There is no app icon yet. `Info.plist` deliberately has no
`CFBundleIconFile`/`CFBundleIconName`, the release workflow copies
no `.icns` into `Contents/Resources`, and the menu-bar panel shows
the serif "Leech" wordmark instead of upstream's app icon image.
macOS therefore shows the generic application icon in Finder, the
Dock and Spotlight, and there is no status-item drop icon (GPUI
0.3 has no verified status-item API in this port; the panel is a
small window, see `src/menu_bar.rs`).

Upstream's mark is the red drop (`packaging/Leech.svg` in
cyriltovena/leech, drawn in code for the status item in
`packaging/menu.m`). To close this gap without inventing a
different identity:

1. Produce `Leech.icns` from the drop artwork at the standard
   sizes (16–1024, @1x/@2x) — on a Mac: `iconutil -c icns` over an
   `.iconset`, or an asset catalog if the bundle ever moves to
   Xcode tooling.
2. Add `CFBundleIconFile` = `Leech` to `Info.plist`.
3. Copy the `.icns` into `Contents/Resources` in the release
   workflow's "Assemble Leech.app" step, before codesigning.
4. Verify on a real Mac (Finder/Dock/Spotlight, Retina sizes);
   CI can only lint the plist and check the file is in the zip.

Until then this note is the record: icon missing, not forgotten.
