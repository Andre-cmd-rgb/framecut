# Framecut TODO

The live tracker. `[x]` done · `[ ]` to do · ⏳ in progress (who is on it) · 🔍 under review · 👤 needs the owner.

The coordinator keeps this file current as work lands; agents report back instead of editing it. Milestones follow [PLAN.md](PLAN.md); rules are in [AGENTS.md](AGENTS.md). Workflow: implementation agent → one review agent that fixes and commits → done.

_Last updated: 2026-12-17._

**Where we are:** milestones 0–2 essentially done, milestone 3 about half. Missing for a real film: dissolves, titles and layers on screen and in exports, and their UI.

---

## Milestone 0 — Foundations

- [x] Cargo workspace, one crate per module (20 crates)
- [x] Standalone: no dependency on other apps' code or tools
- [x] Pinned prebuilt LGPL FFmpeg 9.1 with checksum (`scripts/fetch-ffmpeg.ps1`)
- [x] Test media manifest: 9 iPhone clip pairs + Cinema Teal LUT (`testdata/`)
- [x] Trace format and the playback bench (`framecut-bench`) with regression checks
- [x] `AGENTS.md`: rules, crate table, how to test
- [x] CI: clippy -D warnings on every crate except fc-gpu-d3d11 (pending the engine round)
- [x] Heavy-command queue (`scripts/heavy.sh`, 2 at a time) and screen lock (`scripts/screen.sh`)
- [x] GitHub repo (private) and CI: Linux tests, Windows workspace build/tests, macOS check on `main`
- [x] Windows packaging with a static C runtime and only the needed FFmpeg DLLs (`scripts/package.ps1`)
- [x] Portability checks for macOS and Linux (`cargo check-portable`, `check-portable-linux`)

## Milestone 1 — Playback and power

- [x] Probe and decode with FFmpeg in process (no `ffmpeg.exe`)
- [x] D3D11VA hardware decode on the renderer's own device, frames sampled with zero copies
- [x] Software fallback with a reason (4K HEVC 4:2:2 originals on the 780M)
- [x] Second codec through the same interface (H.264, ProRes)
- [x] Exact rational timeline timing; 60 fps on 24 fps; fractional rates
- [x] Viewer: child window with its own flip-model swap chain
- [x] Audio output and audio clock (cpal/WASAPI), device-loss recovery, silent fallback clock
- [x] Decoder reuse across same-format clips; next clip prepared on its own thread
- [x] Power policy (efficient in both states) with live Windows notifications, battery energy reading
- [x] Headless 90 s bench: 24 fps clean on both profiles; 60 fps 0 dropped, ~1 hitch; ~3–5% of one core
- [ ] ⏳ Stop decoding while the window is hidden; release unused decoders (engine agent)
- [ ] ⏳ "When a frame is at risk": pause background work, step preview resolution down (engine agent)
- [ ] ⏳ No video stall when editing during playback (engine agent)
- [ ] ⏳ Remaining 60 fps present hitches (engine agent)
- [ ] ⏳ Windows memory/thermal pressure; energy meter for plugged-in runs (platform agent)
- [ ] First-use hardware decoder creation still costs 20–40 ms on a new format at 60 fps
- [ ] 👤 Windowed bench with the real display and battery energy, unplugged: `cargo run --release -p fc-bench -- --script cuts --fps 24 --seconds 90` (then `--fps 60`)

## Milestone 2 — One graded shot

- [x] Input profiles as data: Apple Log and Rec.709, suggested from camera metadata
- [x] Grade shader written once (WGSL → HLSL; MSL and SPIR-V checked), CPU mirror and reference agree
- [x] Exposure, white balance, contrast, saturation; `.cube` LUTs incl. camera-log LUTs, with strength
- [x] Highlight roll-off for log sources; correct display encoding for sRGB monitors
- [x] Pixel aspect ratio (anamorphic proxies)
- [x] Color tab in the app: sliders, LUT picker, before/after, one undo step per drag
- [x] Project save/open (atomic, versioned), autosave to a recovery copy
- [x] Export: 4K HEVC 10-bit, 1080p H.264, ProRes 422 HQ; encoders verified by test encodes (AMF here)
- [x] Export validated by probing before publishing; never writes over a source
- [x] Export and FFmpeg review: resampler, packet leak, macOS EAGAIN, seeks with B-frames, audio pre-roll at cuts, never overwrite a source, quiet encoder probes, shared D3D11 lock
- [x] Stream start/end times from packet timestamps (no decode); GPU-rejected formats remembered
- [ ] Export thread budget: decode and encode each get the full budget (up to ~2× on battery) — decide with the power policy
- [ ] Resampler tail not flushed at end of file (a few samples lost when the source isn't 48 kHz)
- [ ] Faster 4K HEVC export: Y′CbCr conversion on the GPU (now 0.63× real time, target >1×)
- [ ] 👤 Export a graded clip and compare on the PC and the iPhone
- [ ] Verify the Apple Log limited-range reading against a grey chart or Apple's LUT
- [ ] Input profile override control in the UI

## Milestone 3 — Assemble a film

**Media**
- [x] Folder import, clips appear as probed, probe cache, recording days
- [x] Verified camera-proxy pairing; thumbnails; relinking
- [x] Audio waveform summaries with a power-aware background service
- [ ] ⏳ Near-free proxy verification (eager at import in every profile, so preview never falls back to software-decoding 4K originals) and cheaper thumbnails for ~600-clip folders (Gemini 4 Neon)
- [ ] Proxy generation for footage without camera proxies (plugged in: background; battery: on request)
- [ ] Prune old probe/thumbnail/waveform caches; normalize path case on Windows; import cancel handle

**Editing**
- [x] Multitrack timeline: append, insert, overwrite, split, trim, ripple delete, move, speed
- [x] Linked audio/video, track lock/mute/solo, undo/redo, multi-clip edits as one step
- [x] Transitions in the model: cross-dissolve, dip to black/white, handle limits
- [x] Generator clips (titles, solid color), opacity, audio gain and fades in the model
- [ ] 🔍 Transitions model review
- [x] Title rendering (`fc-titles`): Inter font, lower thirds, place-and-date, safe areas, fades
- [ ] 🔍 Titles review
- [ ] **Compositing in playback**: dissolves, dips, opacity, titles, solid colors, covered layers skipped, incoming clip prepared before a dissolve
- [ ] **Compositing in export** (same compositor) and audio crossfades/gain/fades in the mixer
- [ ] **App UI**: transitions on the timeline, title editor, opacity/gain controls, waveforms on audio clips, generator clip names, notice when edits remove transitions
- [ ] Deliver page wired to export: presets (call `available_presets` off the UI thread, ~0.6 s first time), progress, cancel, queue on battery
- [ ] J/L faster than 1×, reverse playback

**Playback while editing**
- [ ] Smooth playback during trims, moves, grade drags, scrubbing and J/K/L, with an editing scenario in the bench (Gemini 4 Neon, after the engine round)

## App and UI

- [x] GPUI shell with Resolve-style pages (Media, Edit, Color, Deliver) and a Zed-like look
- [x] Command palette, shortcuts from the README, tooltips
- [x] Status bar: power profile, preview quality, decode path
- [x] App name and logo removed from the top bar; sequence name shown once
- [x] No video drawn while minimized or covered
- [x] UI polish: icons, compact timeline with head frames, media grid with day labels, Source/Timeline switch, grouped inspector, color sliders that show what they change, shot strip on Color, Deliver lists real presets
- [ ] 🔍 UI polish review (on screen, via the lock)
- [ ] Scopes on Color (luma waveform, RGB parade): needs a reduced readback or GPU histogram from the engine
- [ ] Clip head thumbnails at each clip's in-point (needs a catalog thumbnail-at-time call)
- [ ] Track names ("B-roll", "Music"): needs a name field and edit in fc-timeline
- [ ] Prompt to recover autosaved copies at startup
- [ ] Tooltips over the video are hidden by the native viewer window
- [ ] GPUI wakes every vblank while idle (~1–2% of a core): patch or raise upstream
- [ ] Verify DPI changes and moving between monitors

## Milestone 4 — Expand after profiling

- [ ] Position, scale, rotation and keyframes; speed ramps
- [ ] Color wheels, curves, RGB parade, vectorscope, waveform scope
- [ ] Adjustment layers; nested sequences
- [ ] More input profiles: S-Log3, V-Log, D-Log (JSON files)
- [ ] Sequence canvas: resolution and orientation (portrait projects)
- [ ] FCPXML / OpenTimelineIO export
- [ ] Vendor paths when needed: NVDEC/NVENC tuning, Quick Sync

## Ports

- [x] Core crates compile for macOS and Linux; shader translates to MSL and SPIR-V
- [ ] ⏳ macOS and Linux power readers (platform agent; compile-checked)
- [ ] macOS: Metal presentation + VideoToolbox import adapter
- [ ] Linux: Vulkan presentation + VAAPI/Vulkan Video import adapter

## Release

- [ ] Release checks from PLAN.md against `dist/`: clean machine, missing/mismatched DLLs, sleep/resume, battery↔AC during playback, interrupted saves, canceled exports
- [ ] Own minimal LGPL FFmpeg build; ship its notices and source
- [ ] FFmpeg pin expiry: update `scripts/fetch-ffmpeg.ps1` and the CI URL/hash together when the autobuild is pruned
- [ ] 👤 Choose the project license
- [ ] 👤 Decide: ProRes master audio as PCM instead of AAC? Plugged-in frame cache 512 MiB vs the plan's 256 MiB?

## Reviews done

- [x] fc-core · fc-timeline · fc-color · fc-render · fc-catalog · fc-power · fc-platform · fc-gpu-d3d11 · fc-audio · fc-playback · fc-bench · fc-app · fc-waveform · fc-export · fc-export-cli · fc-ffmpeg · fc-media
- [ ] 🔍 fc-titles · fc-timeline (transitions) — in review
