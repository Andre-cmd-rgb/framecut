# Framecut TODO

The live tracker: what's done, what's running, what's next. The coordinator keeps it current as work lands; agents report back instead of editing it (many agents work at once, and one writer avoids conflicts). Milestones refer to [PLAN.md](PLAN.md); rules are in [AGENTS.md](AGENTS.md).

Workflow: implementation agent → one review agent that fixes and commits → done (no re-reviews). Heavy commands go through `scripts/heavy.sh`, screen use through `scripts/screen.sh`.

_Last updated: 2026-12-17._

## Where we are

Milestones 0–2 are essentially done; milestone 3 is half done. Zero-copy hardware playback with sound, a live grade, export in three presets, import with proxies and thumbnails, multitrack editing, waveforms, titles and the transitions model exist. What's missing for a real film: dissolves, titles and layers on screen and in exports, and their UI.

## In progress

| Work | Crates | Agent |
|---|---|---|
| Review: export and FFmpeg (decode + writer) | fc-export, fc-export-cli, fc-ffmpeg, fc-media | review |
| Review: titles | fc-titles | review |
| Review: timeline transitions, generators, opacity, gain | fc-timeline | review |
| Engine improvements: stop decoding while hidden, release unused decoders, skip doomed frames after a stall, "frame at risk" step-down, no stall on edits during playback, 60 fps present hitches, GPU tests for the sRGB viewer encoding and per-channel LUT domains | fc-playback, fc-gpu-d3d11, fc-bench, fc-audio | implementation |
| UI polish pass (the only agent using the screen) | fc-app | implementation |
| Catalog import performance: near-free proxy verification via packet timestamps, cheaper thumbnails, 600-clip folders | fc-catalog | implementation (Gemini 4 Neon) |
| Platform: Windows memory/thermal pressure, energy meter for plugged-in runs, macOS and Linux power readers | fc-platform, fc-power | implementation |
| Advice: whole-project review, playback and export performance | read-only | GPT-6.3 Astra |

## Next, in order

1. [ ] Reviews for the engine improvements, UI polish, catalog performance and platform work.
2. [ ] **Compositing in playback and export** (ARCHITECTURE "Compositing, transitions and titles"): engine uses `Sequence::composite_at`; decode both clips across dissolves; dips; opacity; titles from `fc-titles` (rasterize once, upload once); solid colors; skip covered layers; one compositing pass on the GPU, skipped for a single opaque layer; prewarm the incoming clip before a dissolve; mixer uses `Sequence::audio_parts` (crossfades, gain, fades); export uses the same compositor and audio parts.
3. [ ] **Smoother playback while editing** (Gemini 4 Neon, after the engine round): playback stays smooth during trims, moves, grade drags, scrubbing and J/K/L; add an editing scenario to the bench and measure.
4. [ ] **App UI for milestone 3**: transitions on the timeline (add/remove/drag duration), title clips and a title editor in the inspector, opacity and audio gain/fades, waveforms on audio clips (`fc-waveform`), names for generator clips, notice when an edit removed transitions, Deliver page wired to `fc-export` (presets, progress, cancel, queue on battery).
5. [ ] **Faster 4K export**: convert RGB to Y′CbCr on the GPU (P010 readback instead of RGBA16; planar input on `MediaWriter`); target above real time for the 4K HEVC master (now 0.63×).
6. [ ] **Proxy generation** for footage without camera proxies (plugged in: background; battery: on request, timeline clips only), using the export writer.
7. [ ] **Shuttle**: J/L faster than 1×, reverse playback; frame-accurate scrubbing that stays responsive.
8. [ ] Release checks from PLAN.md against `dist/` (package, missing/mismatched DLLs, sleep/resume, battery↔AC during playback, interrupted saves, canceled exports).

## Backlog

**Editing and color (milestone 4)**
- [ ] Position, scale, rotation and keyframes; speed ramps.
- [ ] Color wheels, curves, RGB parade, vectorscope, waveform scope; adjustment layers; nested sequences.
- [ ] Input profile override control in the UI; more profiles (S-Log3, V-Log, D-Log) as JSON files.
- [ ] Sequence canvas: resolution and orientation (portrait projects; exports are 16:9 today).
- [ ] FCPXML / OpenTimelineIO export to move a project to Resolve.

**Engine and media**
- [ ] First-use hardware decoder creation still stalls 20–40 ms on a new format at 60 fps.
- [ ] Chroma location from files (assumed left-sited); GPU tetrahedral LUT sampling; padding rows when downscaling.
- [ ] Verify the Apple Log limited-range reading against a grey chart or Apple's own LUT.
- [ ] Encoder probe cache keyed by driver version; probe off the UI thread.
- [ ] Vendor paths when needed: NVDEC/NVENC tuning, Quick Sync.
- [ ] Linux FFmpeg needs libva installed (crashes without it); FFmpeg pin expires when FFmpeg-Builds prunes autobuilds: update `scripts/fetch-ffmpeg.ps1` and the CI URL/hash together.
- [ ] Own minimal LGPL FFmpeg build before a public release.

**Catalog and caches**
- [ ] Prune old probe, thumbnail and waveform caches.
- [ ] Normalize paths (case on Windows) so one file isn't two entries.
- [ ] Cancel handle on `ImportJob`; restart deferred verifications when plugged in.

**App**
- [ ] Prompt to recover autosaved copies at startup.
- [ ] Tooltips over the video area are hidden by the native viewer window.
- [ ] GPUI's Windows backend wakes every vblank even when idle (~1–2% of a core): patch or raise upstream.
- [ ] DPI changes and moving between monitors: verify.

**Ports**
- [ ] macOS: Metal presentation + VideoToolbox import adapter (the shader already translates to MSL).
- [ ] Linux: Vulkan presentation + VAAPI/Vulkan Video import adapter (the shader already translates to SPIR-V).

## Needs the owner

- [ ] Windowed playback bench and battery energy, unplugged: `cargo run --release -p fc-bench -- --script cuts --fps 24 --seconds 90` (then `--fps 60`).
- [ ] Export a graded clip and check it looks the same on the PC and the iPhone.
- [ ] Decide: project license (before any public release); ProRes master audio as PCM instead of AAC?; plugged-in frame cache 512 MiB vs the plan's 256 MiB.

## Done

- **Foundations**: Cargo workspace (20 crates), pinned LGPL FFmpeg 9.1 with checksum, CI on GitHub (Linux tests, Windows workspace, macOS check on `main`), heavy-command queue and screen lock, Windows packaging with a static C runtime, test media manifest (9 clip pairs + LUT).
- **Playback (milestone 1)**: D3D11VA decode on the renderer's device, zero-copy into the grade shader, viewer child window with its own swap chain, audio clock (WASAPI via cpal) with device-loss recovery, decoder reuse across same-format clips, prewarm on a separate thread, traces and the bench with regression checks. Headless 90 s cut sequence: 24 fps clean on both profiles; 60 fps 0 dropped, ~1 hitch. About 3–5% of one core.
- **Power**: efficiency-first policy, live Windows power-source/battery-saver/power-mode notifications (no polling), battery energy via the battery driver.
- **Color (milestone 2)**: WGSL shader translated by naga (HLSL; MSL and SPIR-V checked), CPU mirror and f64 reference agree; Apple Log and Rec.709 profiles as data; `.cube` LUTs incl. camera-log LUTs; highlight roll-off for log sources; correct display encoding for sRGB monitors; pixel aspect ratio.
- **Export**: 4K HEVC 10-bit master, 1080p H.264, ProRes 422 HQ; encoders verified by test encodes (AMF on this laptop); validation by probing before publishing; audio from the originals.
- **Timeline**: multitrack edits, ripple, linked clips, undo/redo, batch edits, atomic versioned saves (format 1.1); transitions, generator clips, opacity, gain and fades in the model.
- **Catalog**: folder import with probe cache, recording days, verified proxy pairing (anamorphic proxies too), input-profile suggestion, thumbnails, relinking.
- **Audio extras**: waveform summaries with a power-aware background service.
- **Titles**: `fc-titles` with the bundled Inter font, lower thirds, place-and-date, safe areas, fades.
- **App**: GPUI shell wired to the engine, viewer, catalog, grading and project files; Resolve-style pages; command palette; status bar with power profile and decode path; duplicate app name removed from the top bar.
- **Reviews done**: fc-core, fc-timeline, fc-color, fc-render, fc-catalog, fc-power, fc-platform, fc-gpu-d3d11, fc-audio, fc-playback, fc-bench, fc-app, fc-waveform.
