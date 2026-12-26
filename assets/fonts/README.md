# Bundled fonts

Custom fonts embedded in the binary (no system-font dependence,
no Apple font files). Both families are SIL Open Font License
1.1; licence texts sit beside the fonts.

| File | Face | Source | Version |
| --- | --- | --- | --- |
| `SourceSerif4Display-Regular.ttf` | Source Serif 4 Display Regular — wordmark, sidebar total, hero tile numbers | github.com/adobe-fonts/source-serif | 4.005R |
| `Inter-Regular.ttf` | Inter Regular — UI text | github.com/rsms/inter | 4.1 |
| `Inter-Medium.ttf` | Inter Medium — meta text | github.com/rsms/inter | 4.1 |
| `Inter-SemiBold.ttf` | Inter SemiBold — names, pills | github.com/rsms/inter | 4.1 |

Source Serif 4 Display is the transitional-serif stand-in for
upstream's New York at display sizes; Inter is the SF-like UI
sans. Files are subset with fontTools to Latin, Latin Extended-A
and UI punctuation (· › … ✓ ≥ × – — ‘’ “” arrows), keeping
name tables and kern/liga/tnum features; ~228 KB total.
Characters outside the subset fall back in the GPUI window and
render as `.notdef` in the CPU `--shot`/`--render` paths.
