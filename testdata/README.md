# Test media

Footage stays out of git. [`manifest.json`](manifest.json) records each test file's path, size, SHA-256 and the metadata a probe must report. Tests read files from `media/` (gitignored) and skip quietly when a file is missing, so the suite runs anywhere.

## The set

Nine iPhone 15 Pro clips from Blackmagic Camera, each with its camera proxy, plus one LUT. About 550 MB in total. They were chosen to cover:

| Case | Clips |
|---|---|
| 24 fps, constant rate | C075 (landscape), C076 (portrait) |
| 60 fps with average rate below nominal | C057 |
| Fractional rates | C705 (23.976), C053 (59.94, portrait) |
| 120 fps slow motion | C451 |
| H.264 | C119 (1920x1440), C128 (4K, tagged Rec.709, portrait) |
| ProRes 422 HQ | C120 |
| Anamorphic proxy: 1920x1080 stored with 3:4 pixels, showing the 4:3 original | C119, C120 |
| Creative LUT | `luts/Cinema Teal.cube` |

Originals are 10-bit 4:2:2 HEVC (Rext) in Apple Log unless noted, tagged with BT.2020 primaries and matrix but no transfer. Proxies are 10-bit 4:2:0 HEVC at 1080p, or 720p for the 60 fps clips. Audio is 48 kHz stereo AAC. Its first timestamp differs per clip (800/48000 s for C075, 7/1200 s for C053, 1/240 s for C057, 0 for several), so code must use each stream's own start time.

## Layout

```
media/
  iphone/            originals (read-only)
  iphone/Proxy/      camera proxies, same file names
  luts/
```

## Rules

- Never commit footage. Never modify the files in `media/`; they are read-only copies.
- Keep the set small. Add a clip only for a case nothing else covers, and add it to the manifest with its hash.
- Golden frames and expected timestamps go in this folder when a test needs them.
