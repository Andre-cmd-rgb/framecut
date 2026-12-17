# Bundled font

Titles are set in **Inter 4.1**, bundled so a title looks and rasterizes the same on every
platform, with no system fonts.

| | |
|---|---|
| File | `InterVariable.ttf` (unmodified, 879,708 bytes) |
| SHA-256 | `4989b125924991b90d05b2d16e0e388c48f7d5bb8b30539bbf9c755278d0ccaf` |
| Axes | weight `wght` 100–900, optical size `opsz` 14–32 (14 is the text design, 32 Inter Display) |
| Version | 4.1, released November 2024 |
| Source | <https://github.com/rsms/inter/releases/tag/v4.1>, archive `Inter-4.1.zip` (SHA-256 `9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e`), downloaded 17 December 2026 |
| License | SIL Open Font License 1.1, in [`LICENSE.txt`](LICENSE.txt) (copied unchanged from the archive) |
| Copyright | © 2016 The Inter Project Authors |

The OFL allows bundling and embedding the font in software, including commercial software.
The font can't be sold on its own, and its license must travel with it: ship `LICENSE.txt` with
Framecut's other third-party notices. The crate exposes it as `fc_titles::FONT_LICENSE` for an
about screen.

## Updating

Download the release archive from the official repository, take `InterVariable.ttf` and
`LICENSE.txt` from its root, and update this file's version, sizes and hashes. A new release can
change glyph shapes and spacing, so the pinned layout metrics in `src/layout.rs`
(`layout_metrics_are_deterministic`) will need new values; check the sample images
(`cargo run --release -p fc-titles --example samples`) before accepting them.
