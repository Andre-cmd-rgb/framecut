# Framecut implementation plan

**First decision to make with running software** — Can the reference laptop sustain clean 24 and 60 fps playback with sound and a live grade, both on battery and plugged in, while spending as little energy as possible in both states? Plugged in should be faster, not wasteful. Measure that before investing in the full editor. [Project objectives and workspace](README.md)

A box is ticked when code and tests prove it (checked 23 December 2026). What still needs the real laptop, screen or footage stays open and says so; the owner's exact commands are in [TODO.md](TODO.md#only-the-owner-can-check).

## What we know

Short local tests on 15 December 2026 used throwaway benchmark binaries from an earlier prototype and FFmpeg 9.0.2 on the reference laptop, a Ryzen 7 PRO 7840U with Radeon 780M. Framecut reuses none of that code. These are component measurements. Sustained playback, 60 fps material, thermals, battery life and other machines still need testing.

| Observation | Consequence for Framecut |
|---|---|
| Three iPhone 15 Pro samples had 4K HEVC 10-bit 4:2:2 originals and 1080p 10-bit 4:2:0 camera proxies. All 1,467 frame timestamps matched to the precision reported by ffprobe. | Validate each pair, including orientation, duration, color and timestamps. Use the original presentation times for edit decisions. |
| The 780M cannot hardware-decode HEVC 4:2:2. Media Foundation failed to open the 4K C639 original (0xC00D36B4). Software decoding of 177 frames took 1.61 s for the original vs 0.28 s for the proxy, at 643 vs 148 MiB peak memory. | On this machine, play from proxies. Software-decode originals for paused inspection and export. Never assume a codec name implies hardware support; probe the exact profile and chroma. |
| The proxy decoded in hardware. Median random seek was 18.9 ms across 12 seeks, with 2.6 ms forward and 20.8 ms backward steps. | Retain recent frames for reverse steps and prepare the next clip before cuts. |
| A resident 4K P010 frame rendered at 1080p with Cinema Teal and seven adjustments in 3.60 ms median including readback. Renderer startup took 3.19 s on that run. The prototype presented D3D11 textures in GPUI without CPU readback. | Keep surfaces on the GPU. Compile or warm shaders away from the UI thread. Measure startup separately. |
| A 7.375 s graded 4K export with audio took 4.78 s using AMD HEVC encoding, at about 13 core-equivalents. Limiting decoder and filter threads took 11.23 s and reduced peak process memory from 929 to 695 MiB. | Hardware encoding alone does not make export cheap, and most of that CPU went to software filtering. Move grading to the GPU and measure transfers, so an export is fast in both states without burning cores. Offer to queue long exports on battery. |
| The test set (`media/`, see [test media](testdata/README.md)) mixes 24, 60, 23.976, 59.94 and 120 fps, portrait and landscape, HEVC 4:2:2, H.264 and ProRes HQ. Several clips have an average rate slightly below their nominal rate, and audio starts 800/48000 s after video. | Time everything from presentation timestamps, not from frame counts and nominal rates. Account for stream start offsets. |
| **Framecut, 17 December 2026.** A proxy decoded with D3D11VA on the renderer's own device is sampled straight from the decoder's texture: 1.3 ms decode at p95, the grade matches the CPU reference to a median 0.3/255 (99th percentile 3/255), and a 960x540 render with readback takes 2 ms. A 4K 4:2:2 original decodes in software at 166 frames in 3.0 s with 8 threads. | Zero-copy playback from proxies works on the reference laptop. Originals stay for paused inspection and export. |
| Headless 90-second runs of 30 three-second cuts through all nine test clips (HEVC, H.264, ProRes, 23.976 to 120 fps sources), offscreen, plugged in: 24 fps timeline 2,147 frames, 0 dropped, 0 underflows, 0 hitches at 0.10 cores; 60 fps timeline 5,367 frames, 3 dropped, 13 hitches at 0.13 cores. Battery profile: 24 fps clean (0 dropped, 3 hitches), 60 fps 39 dropped. Windowed with sound, the audio clock drives video with p95 lateness under 7 ms. | 24 fps meets the target on both profiles. 60 fps misses frames at cuts, where creating the next hardware decoder stalls the GPU for 20–40 ms; see "Decoder reuse" under open decisions. Battery energy runs need the owner to unplug the laptop. |
| Opening a session originally took 80–590 ms because `avformat_find_stream_info` decodes frames. Sessions now skip it (MOV headers carry the codec parameters) and open in 1–2 ms on the shared device; the catalog keeps full probes in its cache. | Prepare the next clip on its own thread 1.5 s ahead and keep 300 ms of decoded video queued, so decoder setup never blocks presentation. |

## 0. Foundations for parallel work

Many agents will work on Framecut at once. Make it easy for each one to verify its own change before it touches anything else.

- [x] Create a Cargo workspace with one crate per module boundary in the [architecture](ARCHITECTURE.md). The project and timeline crate builds and tests without GPUI, codecs or a GPU.
- [x] Keep Framecut standalone: no dependencies on other apps' crates or tools. Keep platform code in adapter crates so the core crates build on Windows, macOS and Linux. Add a CI check that compiles the core crates for Linux and macOS targets.
- [x] Pin a prebuilt LGPL FFmpeg build with a fetch script and checksum. Replace it with our own minimal build before a public release.
- [x] Define a test media manifest. Keep footage outside git. Record each file's name, hash and expected metadata in the repo. (Golden frames only when a test needs them; synthetic footage made by the tests covers the rest.)
- [x] Define one trace format for playback and power runs: presentations, drops, queue depth, audio underruns, power profile and energy. Add a bench command that runs a scripted sequence and compares the summary against the last saved run.
- [x] Write agent notes (`AGENTS.md`): module ownership, how to run tests and benchmarks, and the rule that a change to a shared contract updates its tests and every implementation in the same change.

## 1. Prove playback and power

Follow the [modular architecture](ARCHITECTURE.md). Start with one app process, bundled FFmpeg DLLs, a timeline that can run without a window, replaceable media providers and a power policy. Introduce each interface when its first consumer needs it.

Build a minimal native test player in Rust with GPUI, a portable GPU renderer and an audio output clock, on Windows first. Start with FFmpeg's D3D11VA or D3D12VA hardware decoding in process. They reach the same GPU decoder as Media Foundation on AMD, Intel and NVIDIA, and do not rely on the Microsoft Store HEVC extension. Keep the Windows-specific decode import and presentation in a platform adapter, so VideoToolbox (macOS) and VAAPI or Vulkan Video (Linux) can be added later as more adapters.

### First test session

- [x] Follow the [FFmpeg integration and packaging decision](ARCHITECTURE.md#ffmpeg-integration-and-packaging). Use the pinned LGPL shared-library build and matching Rust bindings. Probe a camera file and decode a frame through D3D11VA into a D3D11 texture. Compare the timestamps with the existing reference measurements.
- [ ] Gather short local Blackmagic Camera original/proxy pairs for 24 and 60 fps. Include a long moving shot, a smooth pan, audio sync cues and a difficult seek. Probe the actual rates, including fractional rates such as 23.976 and 59.94. Confirm the 60 fps proxy contains every source frame. Mark that test pending if real footage is unavailable. *The clips are listed in [testdata](testdata/README.md); the tests on them run only where the footage is.*
- [x] Settle the renderer API: grade with portable shaders written once (proposed: wgpu and WGSL), importing decoder surfaces without a CPU copy. Measure the import and grade cost against the 3.60 ms reference above.
- [x] Open a proxy into a hardware decode surface, apply one LUT and present through a small ring of shared GPU textures. Use the audio device clock for playback and a monotonic clock for silent clips. Check whether GPUI's redraw loop holds the source cadence; if it does not, present the viewer through its own swap chain. Record source timestamps, requested frames, successful presentations, dropped frames, audio underruns and queue depth.
- [ ] Run the same edit through hardware and software decoding. Force a hardware failure during a seek. Check frame identity, grade, audio alignment and recovery. Record the chosen path, copies, fallback reason and power cost. *Failures, rejections and recovery are tested (`fc-playback/src/engine/tests/devices.rs`, `fc-ffmpeg/src/cancel_tests.rs`); the same edit on the real graphics card and its power cost are not measured.*
- [x] Add a second input codec such as H.264 through the provider interface. Verify that adding it requires no timeline, grading or project schema changes when its frame layout is already supported. Repeat the 24 and 60 fps tests for each combination claimed as supported.
- [x] Normalize timeline timing with rational rates. Map each output frame to the source presentation timestamps and the 48 kHz audio mix. Account for stream start offsets. Check a 60 fps shot on both a 60 fps timeline and a 24 fps timeline, including intentional slow motion.
- [ ] Implement the first power policy with battery and plugged-in profiles. Switch live on a power change. Unplug and plug in during playback and confirm there is no hitch. *Built; unplugging is the owner's to try.*
- [ ] Measure a single stream, then a scripted 90-second sequence with 20 cuts, two dissolves, one title, music and live grade changes. Count actual display presentations. Distinguish intentional display repeats from missed deadlines. Record the panel refresh rate and any cadence mismatch. *The bench has the scripts (`--script film` and others) and checks every picture; the windowed run is the owner's.*
- [ ] Run the same workload in both profiles. Save a timing trace and a summary for each run. Profile the worst hitch before adding more tools.

### Power profiles

Efficiency is the rule in both profiles. Do only the work the user needs, finish it and go idle. Use the cheapest verified path that meets the deadline. Plugged in, the same work finishes faster because the processor and GPU run at higher power limits. The plugged-in profile raises a few ceilings where the extra work is useful; it never adds work just because power is available.

| | Battery | Plugged in |
|---|---|---|
| Preview | Camera or generated proxy, at most the viewer's size | Same cheapest path by default. Originals at viewer size only when the GPU decodes them in hardware and the user wants full quality |
| Background work | Paused, except thumbnails that are on screen | Proxies, thumbnails and waveforms for media in the project, at low priority, then stop |
| CPU | Small decoder pools | Pools sized to the job. More threads only when they shorten the job without raising its total energy |
| GPU | Integrated on machines with two | Integrated by default. Discrete only for jobs that measurably benefit, such as heavy exports |
| Export | Queue for later, or run with limited threads on request | Hardware encoder, as fast as the machine allows without wasted work |
| Idle | No redraws, no polling | Same |

Battery saver forces the battery profile. The user can override either profile.

### Proposed targets

| Metric | Initial acceptance target |
|---|---|
| 24 fps timeline | 41.67 ms frame interval. Aim for under 15 ms of active processing per frame at p95. |
| 60 fps timeline | 16.67 ms frame interval. Aim for under 8 ms of active processing per frame at p95. |
| Sustained playback | Zero unintended dropped or repeated timeline frames after preroll in each supported test and profile. Zero audio underruns and less than one frame of A/V drift. |
| Interaction | Warm seek to visible frame under 80 ms at p95 over 100 seeks. Slider change visible in under 33 ms at p95. First image of an indexed clip under 500 ms. |
| Resource use | Aim for under 0.5% total machine CPU when idle, under 5% for simple playback on battery and 0.5–1 GiB working set during typical editing. Track shared GPU memory separately. |
| Battery | Explore 3–6 W above idle for light editing and 5–10 W above idle for simple playback. Treat these as hypotheses until measured at both frame rates. |
| Plugged in | Full viewer resolution with a live grade at 24 and 60 fps. Background proxy generation never causes a dropped playback frame. 4K HEVC export faster than real time; the measured trial ran at 1.5×. Energy per task no higher than on battery for the same work, measured as package or wall power over the run. |

**Measure energy over time.** Fix brightness, refresh rate, Windows power mode, speaker volume, radios and background workload. Record the idle laptop baseline, then measure total battery energy consumed in Wh over each timed run. Divide by elapsed hours for average watts. Report both the total and the increase over idle. Log CPU, GPU decode and compute use, memory, disk traffic, temperatures and preview resolution alongside the results. A slower operation can still use more total energy.

**Measure plugged-in speed and energy over time.** Record wall time, frame pacing, temperatures and package power where available. Compare energy per task with the battery run. A 10-minute sustained run must not throttle into dropped frames.

Run three passes per condition, separating first launch from warm playback. Follow with a one-hour offline session on battery covering import of a 500-clip folder, skimming, trimming, grading, pauses and continuous playback. Compare the first and last ten minutes for throttling. Record full-quality and reduced-preview results separately.

### When a frame is at risk

1. Pause thumbnail generation, indexing, waveform analysis and background renders. Drop obsolete scrub requests.
2. Reduce scope refresh and preview resolution one step, for example from 1080p to 720p. Show the active quality. Keep the requested timeline rate, audio clock and export settings intact.
3. If decoding is the bottleneck, use a verified lighter proxy. Scaling after decode alone cannot solve a decode bottleneck.
4. For expensive stacked effects, offer a cached preview of just the selected range. Invalidate only ranges affected by an edit. Make sustained overload visible and record every missed frame.

Keep the simplest path cheap in both profiles. Start with a 256 MiB budget for decoded history and thumbnails, plus separately measured decoder pools, render targets and audio. Regrade a paused frame from its existing texture. Stop continuous redraws when idle. On battery, avoid full-library transcoding, background exports and automatic full-resolution redecoding on every pause.

## 2. Finish one shot

- [x] Add file import, trim handles, frame stepping, undo, autosave and relinking. Keep originals read-only. Save versioned project data atomically, maintain backups and recover after abrupt termination.
- [x] Add the input profile registry. Ship Apple Log first and a plain Rec.709 profile second to prove the registry. Suggest a profile from camera metadata and allow overrides, because the tested files lacked reliable transfer tags. Flag unhandled HLG and PQ sources.
- [x] Convert the tagged YUV matrix and range correctly. Decode each source through its profile into floating-point scene light in the working space, preserve highlight headroom, then apply exposure, temperature and tint before the display transform.
- [ ] Provide a neutral Rec.709 view, contrast, highlights, shadows, saturation, luma curve, waveform and before/after. Add imported .cube LUTs with strength. A combined log-to-709 LUT receives the re-encoded balanced log signal and replaces the neutral conversion. Blend the two outputs in a common space. Apply a Rec.709 creative LUT after conversion. *Open: highlights, shadows, the luma curve and the waveform (scopes are cut from v1).*
- [ ] Export the selected range from the original with synchronized audio. Verify frame identity, range, matrix, primaries, transfer, orientation and duration. Test bright water, skin, gradients and warm interiors. Compare the original-quality preview with the pre-encode output and measure compression separately. *Built and tested on synthetic footage (`fc-export/tests/film/`); real shots on a PC and an iPhone are the owner's to compare.*
- [x] Export the same sequence with two presets. Disable one encoder, check that only affected presets become unavailable, and confirm the project still opens and plays. Never silently change a requested delivery format.

**Pass when** a graded shot can be trimmed, saved, reopened and exported in 4K with matching edit boundaries and a consistent SDR appearance on a PC and iPhone. Repeat the playback tests with the actual grading pipeline in both power profiles.

## 3. Assemble a film

Build the timeline model for multiple tracks from the start. Use stable clip IDs, exact source ranges, timeline positions, linked audio, per-clip grades, track order and explicit transition handles. Start with a magnetic main track. Add independent overlays, titles, ambience and music as needed.

- [x] Show the first usable clips immediately. Index folders incrementally by recording day and generate visible thumbnails first. Cache small waveform summaries on disk.
- [ ] Cut from v1: generate proxies for footage without camera proxies. Plugged in, generate them in the background. On battery, generate only on request, for clips on the timeline.
- [ ] Add append, insert, split, trim, ripple delete, reorder, snapping, markers, track locks, mute and solo. Keep music anchored when picture edits ripple. Make the behavior of linked sound visible. *Open: markers.*
- [x] Add cross-dissolves, dips to black, titles and lower thirds. Limit transitions to available source handles. Composite titles after the picture grade. Include audio gain and fades.
- [ ] Add a shared film look with per-shot corrections and copy/paste. Keep browser, viewer, inspector and timeline resizable with remembered layouts and keyboard focus. *Open: the shared look. Copy and paste, and the layout, are done.*
- [x] Evaluate only layers visible at the playhead. Skip fully covered video while preserving audible tracks. Decode both shots near a dissolve and release unneeded surfaces after the join.

**Pass when** a real multi-clip film with B-roll, transitions, titles and mixed audio survives close and reopen, relinking and export. Run the playback matrix again with one, two and four visible layers in both power profiles. Document the maximum sustained workload at each rate and preview resolution.

## 4. Expand after profiling

Prioritize position, scale, rotation, opacity and keyframes, then clip speed in the app, speed ramps, color wheels, curves, RGB parade, vectorscope, adjustment layers and nested sequences. Add more input profiles, such as S-Log3, V-Log and D-Log, and vendor-specific providers, such as NVIDIA NVDEC/NVENC and Intel Quick Sync, when someone needs them. Export timelines as FCPXML or OpenTimelineIO so a project can move to Resolve. Track the cost of each addition on battery. Keep multicam, motion tracking, third-party plug-in loading, advanced audio mixing and HDR mastering outside the first release.

## Release checks

- [ ] Install the package on a clean Windows machine without system FFmpeg. Test offline import, thumbnail creation, hardware playback, software fallback and export. Confirm the loaded DLLs come from the package and no `ffmpeg.exe` or `ffprobe.exe` child process starts.
- [ ] Test a missing or incompatible DLL in an isolated installation. Check the repair message, then restore the package and reopen the same project. Verify build records and redistribution notices.
- [ ] Package the Windows icon. Verify missing media, mismatched proxies, interrupted saves, canceled exports, battery-to-AC changes and sleep/resume. Render to a temporary file and publish only after validation. If an original is missing, offer relinking before final export.
- [ ] If another PC is available, such as a desktop with an NVIDIA GPU, smoke-test import, playback and export on it without any tuning.
- [ ] Before a public release, choose the project license, confirm the FFmpeg build contains no GPL-only components, and ship its notices and source.

## Open decisions

- **Project license** — Choose before the first public release.
- **Renderer API** — Settled (December 2026): one WGSL shader, translated by naga at build time, drawn by a thin native backend per platform (Direct3D 11 on Windows, sharing its device with the decoders). wgpu stays an option for a port.
- **Working color space** — Settled: scene-linear with Rec.2020 primaries, which Apple Log already uses.
- **Viewer presentation** — Settled: a child window with its own flip-model swap chain over the app's viewer area, so video presents at the source cadence and the UI redraws only on change. Overlays drawn by the UI (menus, palette, dialogs) hide the viewer while open; tooltips move beside it.
- **Decoder reuse** — Creating a hardware decoder on the shared device stalls other GPU work for 20–40 ms on the 780M, growing with the surface pool. Settled: decoders are reused across clips of the same format, and the next clip's is opened ahead on its own thread. A new format at 60 fps still pays the 20–40 ms once.
- **Own FFmpeg build** — When to replace the prebuilt build with a minimal one of our own. Before the first public release at the latest.
