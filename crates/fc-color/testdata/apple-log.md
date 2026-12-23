# Apple Log reference data

What `tests/apple_log.rs` checks Framecut's Apple Log reading against, where each value comes from, and what real iPhone footage shows. Checked on 2026-12-17.

## Sources

- **Apple Inc., *Apple Log Profile White Paper* (September 2023).** Listed at <https://developer.apple.com/download/all/?q=Apple%20log%20profile>; the file is <https://download.developer.apple.com/Developer_Tools/Apple_Log_profile/Apple_Log_Profile_White_Paper.pdf>. Both need an Apple Account sign-in (they redirect to `developer.apple.com/unauthorized/`), so the paper was not read directly for this check. Its curve and constants reach us through two independent copies that agree digit for digit:
  - the ACES input transform Apple supplied to AMPAS, [`IDT.Apple.AppleLog_BT2020.ctl`](https://github.com/ampas/aces-dev/blob/528c78fe2c0f4e7eb322581e98aba05de79466cb/transforms/ctl/idt/vendorSupplied/apple/IDT.Apple.AppleLog_BT2020.ctl) (decode only, normalized input, Rec.2020 primaries);
  - colour-science, [`apple_log_profile.py`](https://github.com/colour-science/colour/blob/develop/colour/models/rgb/transfer_functions/apple_log_profile.py) (both directions; "the captured pixel P value uses floating point encoding normalized to the [0, 1] range"; doctest 0.18 → 0.4882724…).
- **The paper's code values**, as others quote them: 18% grey at 10-bit full-range code 500 ([CineD](https://www.cined.com/log-cam-and-raw-cam-bring-open-gate-raw-and-log-video-to-older-iphones-a-skeptical-look/)); 18% grey 0.488, 90% white 0.682, 1200% at 1.0 ([iReelz](https://ireelz.com/blog/apple-log-vs-apple-log-2-which-lut)); black 15.0, grey 48.8, white 69.5 IRE ([Antler Post](https://antlerpost.com/colour-spaces/AppleLog.html)). All follow from the formula below.
- **Capture format.** AVFoundation's [`AVCaptureColorSpace.appleLog`](https://developer.apple.com/documentation/avfoundation/avcapturecolorspace/applelog) is "BT2020 as the color primaries, and an Apple-defined Log curve"; Apple Log is captured in the 10-bit *video range* bi-planar pixel formats (`x420`, `x422`, see Apple's [pixel format identifiers](https://developer.apple.com/documentation/corevideo/pixel-format-identifiers)). Every Apple Log clip in `media/` probes as `color_range=tv`.
- **Apple's Apple Log → Rec.709 LUT.** <https://download.developer.apple.com/Developer_Tools/Apple_Log_profile/AppleLogLUTsv1.zip>, reported to hold Log → linear and Log → Rec.709 `.cube` files. Same Apple Account sign-in, so it was not downloaded: SHA-256 unknown. No public license grants redistribution, so it never goes in git or `media/`.
- **Apple Log 2** (iPhone 17 Pro, 2025) keeps this curve but records Apple Wide Gamut primaries and tags them unspecified; it needs its own profile and is out of scope here.

## The curve

Scene reflectance `R` (0.18 is an 18% grey card) to normalized signal `P`:

```
P = γ · log2(R + β) + δ     R ≥ Rt
P = c · (R − R0)²           R0 ≤ R < Rt
P = 0                       R < R0

R0 = −0.05641088   Rt = 0.01   c = 47.28711236
β = 0.00964052     γ = 0.08550479   δ = 0.69336945
```

Decoding switches segments at `Pt = c · (Rt − R0)² ≈ 0.20855`. The two segments meet in value and slope to about 1e-8, the precision of the eight-digit constants.

## Code values

The paper states code values on the full 0–1023 scale of `P`. The file stores `P` in 10-bit limited range, `64 + 876 · P`, as its tag says.

| Scene | `P` | Paper code (`1023 · P`) | File code (`64 + 876 · P`) |
|---|---|---|---|
| 0% (black) | 0.15048 | 154 | 196 |
| 18% grey | 0.48827 | 500 | 492 |
| 90% white | 0.68169 | 697 | 661 |
| 1200% (`P = 1`) | 1.00000 | 1023 | 940 |
| Top code 1023 (`P = 1.0947`) | — | — | 1023: reflectance 25.9, 7.17 stops over grey |

The camera writes super-whites above 940; Framecut decodes them on the log segment rather than clipping them. In the neutral Rec.709 view, 18% grey lands on the BT.709 OETF of 0.18: 40.9% signal, 10-bit limited code 422, 8-bit full-range 104.

## Running the LUT comparison

Download Apple's zip with an Apple Account, unzip it where Git ignores it (for example under `target/apple-log/`), then, with the LUT's full path (tests run in the crate's folder):

```
scripts/remote.sh --artifact tests --crates fc-color
FRAMECUT_APPLE_LOG_LUT='C:/<repository>/target/apple-log/<Apple Log to Rec.709>.cube' \
  scripts/run-tests.sh target/remote-artifacts/tests-<id> --no-capture compare_with_apples_lut
```

Record the zip's SHA-256 here when you do. The LUT includes Apple's own tone curve and gamut mapping, so the test fails only on reading errors (grey a stop or more away, lifted black, rotated hues, halved or doubled saturation) and prints the rest.

## Real footage

Four frames each of four clips (iPhone 15 Pro, Blackmagic Camera, Apple Log, all tagged `tv`), measured with `examples/apple_log_footage.rs` through the CPU reference pipeline, every second pixel for the 4K clips:

| Clip | ISO | Y′ codes (min–max; p1, p50, p99) | Scene light, stops vs 18% (p0.1, p50, p99.9) | Rec.709 view luma (p0.1, p50, p99.9) | View: a channel at 1 |
|---|---|---|---|---|---|
| C075, HEVC 4K, interior | 766 | 251–959; 296, 461, 937 | −3.32, −0.43, +6.07 | 0.081, 0.343, 1.000 | 1.1% |
| C705, HEVC 4K, night interior | 1361 | 174–1023; 234, 383, 536 | −6.04, −1.60, +3.70 | 0.012, 0.210, 0.952 | 0.006% |
| C057, HEVC 4K 60 fps, interior | 438 | 194–828; 239, 492, 678 | −5.03, +0.01, +4.10 | 0.025, 0.410, 0.978 | 0% |
| C120, ProRes 422 HQ 1920×1440 | 107 | 219–787; 308, 526, 635 | −4.30, +0.49, +2.79 | 0.041, 0.491, 0.923 | 0% |

What it shows:

- **The range is limited, as tagged.** C075's clipped highlights pile up at exactly code 940: 57,774 pixels in one frame at 940, against 2,974 at 939 and 5,173 at 941. Code 940 is `P = 1`, reflectance 12.0, the top of the paper's curve, so the camera clips where the limited-range reading says the curve ends. Read as full range, the same pile would sit at `P = 0.919`, an arbitrary point 5.07 stops over grey.
- **Nothing is raised.** No code is below 64 and fewer than 0.001% of pixels have an R′G′B′ channel below `P = 0`. The darkest 0.1% of the night clip land 6 stops under grey (view luma 0.012), and 0.012% of its pixels are at or below scene black, which is sensor noise around black. Read as full range, the same blacks would be lifted to view luma 0.042.
- **Mid-grey sits where it should.** C057, a normally exposed scene, has its median pixel 0.01 stops from 18% grey, and the view shows it at luma 0.410, Rec.709 grey being 0.409.
- **Super-whites exist but are rare.** Codes above 940 (`P > 1`) are 0.10% of C075 (overshoot around the clipped area, up to 960) and 0.002% of C705 (a small bright highlight, up to 1023, which decodes to 25.9, 7.17 stops over grey). The neutral view's shoulder reaches display white at `P = 1`, so it shows them as white; they keep their values in the working space for grading.
- **Clipping in the view is gamut, not level.** The pixels with an output channel at 0 (0.65% in C075) are saturated colors outside Rec.709; none has all three channels at 0 except 0.001% of the night clip.

To repeat it: extract raw frames with the command in the example's header, then run the example on them.
