# Bundled fonts

Titles are set in **Inter 4.1**, bundled so a title looks and rasterizes the same on every
platform, with no system fonts. Characters Inter lacks fall back, per run and by Unicode script,
to a bundled **Noto Sans** font for that script (regular weight only). The table of fonts is
`FONTS` in [`src/font.rs`](../src/font.rs); `fc_titles::bundled_fonts()` lists them with their
licenses and sizes.

## Inter (every script it covers: Latin, Greek, Cyrillic)

| | |
|---|---|
| File | `InterVariable.ttf` (unmodified, 879,708 bytes) |
| SHA-256 | `4989b125924991b90d05b2d16e0e388c48f7d5bb8b30539bbf9c755278d0ccaf` |
| Axes | weight `wght` 100–900, optical size `opsz` 14–32 (14 is the text design, 32 Inter Display) |
| Version | 4.1, released November 2024 |
| Source | <https://github.com/rsms/inter/releases/tag/v4.1>, archive `Inter-4.1.zip` (SHA-256 `9883fdd4a49d4fb66bd8177ba6625ef9a64aa45899767dde3d36aa425756b11e`), downloaded 17 December 2026 |
| License | SIL Open Font License 1.1, in [`LICENSE.txt`](LICENSE.txt) (copied unchanged from the archive) |
| Copyright | © 2016 The Inter Project Authors |

## Noto Sans Arabic (fallback for Arabic)

| | |
|---|---|
| File | `NotoSansArabic-Regular.ttf` (unmodified, 142,140 bytes), from `NotoSansArabic/unhinted/ttf/` in the archive |
| SHA-256 | `bd86ca02f087d7f3c3788ba458fb6b73744c7639ed276b8d870dba6def6c40d0` |
| Version | 2.013, released 15 October 2025 |
| Source | <https://github.com/notofonts/arabic/releases/tag/NotoSansArabic-v2.013>, archive <https://github.com/notofonts/arabic/releases/download/NotoSansArabic-v2.013/NotoSansArabic-v2.013.zip> (SHA-256 `1301aceaea84c501cf2e6dcfb3182e2328c8eae5725817fcb239672bda7154f1`), downloaded 17 December 2026 |
| License | SIL Open Font License 1.1, in [`NotoSansArabic-LICENSE.txt`](NotoSansArabic-LICENSE.txt) (the archive's `OFL.txt`, unchanged) |
| Copyright | © 2022 The Noto Project Authors |

Arabic letters join, so tracked styles (place and date) set Arabic runs untracked.

## Noto Sans Tifinagh (fallback for Tifinagh)

| | |
|---|---|
| File | `NotoSansTifinagh-Regular.ttf` (unmodified, 59,124 bytes), from `NotoSansTifinagh/unhinted/ttf/` in the archive |
| SHA-256 | `bfc82bcdf511b49a1579023610a7aeb98256b7d8dab5cb0c75d7a09eac2d5431` |
| Version | 2.006, released 28 June 2023 |
| Source | <https://github.com/notofonts/tifinagh/releases/tag/NotoSansTifinagh-v2.006>, archive <https://github.com/notofonts/tifinagh/releases/download/NotoSansTifinagh-v2.006/NotoSansTifinagh-v2.006.zip> (SHA-256 `6d90b8cac0aba52fa4599b5a3fed5def0d29fb8eee01a328d10399275d8636db`), downloaded 17 December 2026 |
| License | SIL Open Font License 1.1, in [`NotoSansTifinagh-LICENSE.txt`](NotoSansTifinagh-LICENSE.txt) (the archive's `OFL.txt`, unchanged) |
| Copyright | © 2022 The Noto Project Authors |

## Size

The fonts are compiled into the binary. Inter is 879,708 bytes; the fallbacks add 201,264 bytes
(Arabic 142,140, Tifinagh 59,124). The unhinted builds are used because titles are rasterized
from unhinted outlines, so hinting tables would be dead weight. The test
`bundled_fonts_and_their_size` in `src/font.rs` pins every size, so a change shows up in review.

Not bundled: CJK (a Noto Sans CJK subset is several megabytes; it should load on demand) and
emoji (color fonts need a different rasterizer). Those characters draw as Inter's missing-glyph
box.

## Licenses

The OFL allows bundling and embedding the fonts in software, including commercial software.
The fonts can't be sold on their own, and their licenses must travel with them:
`scripts/package.ps1` ships `LICENSE.txt` as `Inter-LICENSE.txt` and every
`Noto*-LICENSE.txt` under its own name. The crate exposes each license through
`fc_titles::bundled_fonts()` (and Inter's as `fc_titles::FONT_LICENSE`) for an about screen.

## Adding or updating a font

Download the release archive from the official repository, take the unhinted `.ttf` and the
license from it, and record the version, sizes, hashes and URLs here. To add a fallback, add a
row to `FONTS` in `src/font.rs` with the scripts it covers, name its license
`<Family>-LICENSE.txt` so the packaging script ships it, and update the size test. A new Inter
release can change glyph shapes and spacing, so the pinned layout metrics in `src/layout.rs`
(`layout_metrics_are_deterministic`) will need new values; check the sample images
(`cargo run --release -p fc-titles --example samples`) before accepting them.
