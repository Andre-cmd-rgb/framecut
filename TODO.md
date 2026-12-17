# Framecut TODO

The live tracker. `[x]` done · `[ ]` to do · ⏳ in progress (who is on it) · 🔍 under review · 👤 needs the owner.

The coordinator keeps this file current as work lands; agents report back instead of editing it. Milestones follow [PLAN.md](PLAN.md); rules are in [AGENTS.md](AGENTS.md). Workflow: implementation agent → one review agent that fixes and commits → done.

_Last updated: 2026-12-17._

**Where we are:** milestones 0–2 essentially done, milestone 3 about half. Missing for a real film: dissolves, titles and layers on screen and in exports, and their UI. The GPT-6.3 Astra performance review (2026-12-17) is folded in below. Its order: protect export files and find the cut stalls, then GPU P010 export and live grading, then AMF texture input and present pacing.

**Stopped for the night (2026-12-17, ~23:55).** Every agent was told to commit only verified work, leave unverified work uncommitted in the tree (described in its report) and stop. To resume, read the agents' final reports, then:
1. Start reviews for whatever finished without one: export safety and timing, P010 shader, app UI wave 1 (incl. timeline scrubbing/scrolling), timeline chunk 2, Gemini's fast probe.
2. Engine half of the scrubbing priority (Gemini 4 Neon), now that the engine review is done.
3. Compositing wave 1 (fc-render passes after the P010 shader; fc-audio and fc-bench rows), then wave 2.
4. Uncommitted files left in the tree belong to the agent whose report names them; check `git status` against the reports before committing anything.
5. App UI: chunk 1 (shared pieces) is committed (`6bc8aac`). The timeline smoothness rewrite (cached panel views, only visible clips, at most one seek per frame with the latest winning, wheel/trackpad/pinch, vertical scroll, `FRAMECUT_UI_STATS=1`), recovery (chunk 12) and transport (chunk 14) are **uncommitted and never compiled**. fc-app in the working tree may not build. A backup is at `refs/wip/claude-ui-wave1` (`e7577a8`). Next: compile and fix it (the source viewer's scrub doesn't send its seek yet), measure before/after on the stress project, commit, review.
8. Gemini's fast probe is **uncommitted** in `fc-ffmpeg/src/{lib,probe,probe_tests}.rs`. It's 5–15× faster per file and equal on every file tested so far. To fix before committing: the AAC `profile` differs on C057 (`find_stream_info` leaves it `None` there; the fast path decodes one packet and gets "LC"), and the test fixture's rotation sign (`probe_tests.rs` ~172). Then run all 34 equality files, tests, clippy, and the 9- and 600-clip benches.
7. Engine review: `43b6cf5` (fc-audio swap fixes) and `0ddedf3` (fc-gpu-d3d11 releases closed decoders' views; strict clippy clean, so move it to the strict CI step) are in. Its fc-playback fixes are **uncommitted** pending the bench: the opener closes idle decoders after `clear()`, the render lead is capped at 4 ms, step-up backoff 2→32 s, no duplicate decoder at a cut, sturdier tests (`engine.rs`, `health.rs`, plus an ARCHITECTURE.md paragraph). To land them, run cuts at 24 and 60 fps plus `--seconds 60 --edit-every 3` in one `--exclusive` call, then commit with the drafted messages in the reviewer's scratchpad `msg/`. The app wiring (StatusSink forwarding, `set_video_visible`) lives in the uncommitted fc-app work.
6. Timeline chunk 2 is committed (`19a14da`, needs review): `Project::preview` (0.3 ms per drag step at 200 clips, linear in clips), `RippleTrim`, `Slip`, `Slide`, track names (save format 1.2), `PlaceGeneratorOnNewTrack`. Then fc-app switches `edit_preview.rs` to `Project::preview`. Owner decision: with `with_linked: false`, ripple edits on a J-cut can shift a picture without its earlier-starting sound (sync breaks silently; the app defaults to `true`).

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
- [ ] 🔍 Hidden window: no decode or draw, clock and sound continue; decoders released on timeline change and `Engine::clear()`
- [ ] 🔍 At-risk health with hysteresis; preview steps down to 2/3 (≤720 lines) on repeated trouble, full quality on pause (pausing background work comes with the shared budget)
- [ ] 🔍 Edits during playback keep queued frames that look the same; audio re-mixed and swapped in without a lock
- [ ] 🔍 60 fps present hitches: D3D11 lock contention with decoders → decode-side flush, render lead. Bench now 24 and 60 fps: 0 dropped, 0 underflows, 0 hitches
- [ ] 🔍 Cut stalls fixed: next clip resolved on the opener once per boundary, compatible idle decoder reused, `resolve_ms` traced
- [ ] 🔍 Audio: lock-free swap of queued audio, contention counted apart from underruns; last picture held to the sequence end so its sound plays out
- [ ] FFmpeg decoders on a private D3D11 lock (renderer lock wait 0.7 ms vs 3.1 ms)
- [ ] Occasional 6–8 ms driver `Flush` spikes
- [ ] A seek into an unprobed clip still resolves on the decode thread
- [ ] Tune at-risk thresholds on battery
- [x] Windows memory pressure (resource notifications, no polling); energy meter: RAPL package + per-core via EMI without admin, battery. Thermal: no non-polling source on Windows, stays None (reviewed)
- [ ] Energy meter in `fc-bench`: package joules and watts, idle stretch subtracted, rail name stored for regression checks
- [ ] First-use hardware decoder creation still costs 20–40 ms on a new format at 60 fps
- [ ] Present pacing: wake with a measured render lead; frame-latency waitable swap chain (`SetMaximumFrameLatency(1)`); DXGI present statistics for real displayed cadence
- [ ] Clock handoff when the first audio clip is added, or the last removed, during playback
- [ ] Renderer draw lock also covers parameter building and LUT work: move CPU work outside it
- [ ] Software upload: two rotating upload textures instead of `UpdateSubresource` into an in-flight one
- [x] One CPU budget for all active work (`WorkBudget::split`) and composition ceilings (`composition_limits`) in fc-power, reviewed (one decode capped at 16 threads)
- [ ] Adopt the budget in fc-app (owner of the split), fc-playback, fc-export, fc-catalog, fc-waveform. Decide then: thumbnails and waveforms as separate demands (each service caps itself at 4 today); import probing as a demand; memory pressure should cut memory (queues, caches, surfaces), not threads (today it drops the total to 4); cap `decide()`'s `decoder_threads` at 16 with a bench run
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
- [ ] ⏳ **Export can delete an unrelated `*.framecut-partial.*` file**: unique exclusive temp, publish atomically, protect all project sources (export agent)
- [ ] ⏳ Export thread budget: decode and encode share one budget, measured 2/4/6/8 threads (export agent)
- [ ] ⏳ Resampler tail flushed at end of file; audio packet errors reported in export (export agent)
- [ ] ⏳ Writer spawns up to 8 threads per frame for the gain pass → persistent pool (export agent)
- [ ] ⏳ Export timing split per stage, unique run ids in summaries, AMF tuning table (export agent)
- [ ] Faster 4K HEVC export, step 1: P010 conversion on the GPU. Shader done (`daac926`, needs review): `fc_render::CONVERT_WGSL`, `fs_luma` → R16, `fs_chroma` → RG16, fixed-point so GPU = CPU mirror bit for bit (checked on the 780M), swscale-identical siting, within 1 code of swscale. Next: D3D11 wiring (build.rs translation, two passes after the grade, 25 MB readback instead of 66 MB), writer accepts P010 planes and skips gain and swscale
- [ ] Faster 4K HEVC export, step 2: render into a D3D11 `hw_frames_ctx` P010 pool and hand textures to AMF directly; `MediaWriter` negotiates planar/GPU inputs
- [ ] `GpuSurface`/`GpuDevice` raw pointers behind safe traits → unsafe contract or typed lease; verify device identity on import, fall back to CPU frames
- [ ] Export rejects unsupported operations and missing LUTs before rendering (no silent grade fallback)
- [ ] 👤 Export a graded clip and compare on the PC and the iPhone
- [x] Apple Log reading verified: formula exact to 1e-12 over every code (Apple ACES IDT + colour-science), limited range confirmed on footage (camera clip piles at code 940), 18% grey → code 492 → Rec.709 0.409; tests in `fc-color/tests/apple_log.rs`
- [ ] 👤 Run the Apple LUT comparison (needs an Apple Account to download `AppleLogLUTsv1.zip`): `FRAMECUT_APPLE_LOG_LUT=<cube> cargo test -p fc-color`
- [ ] Super-whites (codes 941–1023, up to +7 stops) show as plain white in the neutral view: consider reaching display white at the top code
- [ ] Apple Log 2 (iPhone 17 Pro): same curve, Apple Wide Gamut primaries; needs its own input profile
- [ ] Input profile override control in the UI

## Milestone 3 — Assemble a film

**Media**
- [x] Folder import, clips appear as probed, probe cache, recording days
- [x] Verified camera-proxy pairing; thumbnails; relinking
- [x] Audio waveform summaries with a power-aware background service
- [x] Near-free proxy verification by packet timestamps, eager in every profile; fast f32+LUT thumbnails (within 1/255 over 4.9 M pixels) with decoder reuse; per-folder probe-cache bundles. Reviewed: bundle and store fixes, old caches migrate, thumbnail cache v2 (old milky thumbnails re-render), decoder reuse only between same-color streams. 600-clip import: 7–11 s cold, 59–84 ms warm
- [ ] Decide: on battery, eager verification reads the first and last GOP of both files (~80 MB for 9 clips, ~5 GB for 600). Read times from the MOV sample tables in fc-ffmpeg (no media reads), or verify on open when on battery
- [ ] `switch_source` can carry the previous clip's container colors to an untagged H.264 stream: fix in fc-ffmpeg (fc-playback reuses decoders at cuts)
- [ ] ⏳ Probe without `avformat_find_stream_info` when headers suffice (~90% of cold import; 600 clips 22 s → ~3 s projected), identical results proven per file (Gemini 4 Neon)
- [ ] Faster thumbnail decode: reduced-resolution or keyframe hint in `DecodePreferences`, or hardware decode for thumbnails when playback is idle (36 ms of 41 ms per thumbnail is decode)
- [ ] Proxy generation for footage without camera proxies (plugged in: background; battery: on request)
- [ ] Prune old probe/thumbnail/waveform caches; normalize path case on Windows; import cancel handle

**Editing**
- [x] Multitrack timeline: append, insert, overwrite, split, trim, ripple delete, move, speed
- [x] Linked audio/video, track lock/mute/solo, undo/redo, multi-clip edits as one step
- [x] Transitions in the model: cross-dissolve, dip to black/white, handle limits
- [x] Generator clips (titles, solid color), opacity, audio gain and fades in the model
- [x] Transitions model review: exact handles at fractional rates and speeds, no flash frames, −3 dB crossfades, 20k damaged files without a panic; `composite_into`/`audio_parts_into` reuse the caller's list
- [x] Stale transitions dropped on load and reported (`Project::dropped_transitions()`), fuzzed
- [ ] Show `dropped_transitions()` in the app and clear it after a save
- [x] Roll edit (`Edit::Roll`) keeps the transition on the cut; source frames identical across the cut at fractional rates and speeds
- [x] Every dip reaches pure color at the frame nearest its midpoint (`TransitionLayer::weights()` is the only entry point)
- [ ] Playback must cope with a loaded transition whose tail reads past the end of shorter media (kept loadable by design)
- [ ] Locked linked track refuses the whole transition edit with `with_linked`: fine by design, explain it in the UI
- [x] Title rendering (`fc-titles`): Inter font, lower thirds, place-and-date, safe areas, fades
- [x] Titles review: right-to-left and mixed-script lines, Unicode line breaking (CJK, URLs, soft hyphens), hostile specs bounded, per-line buffers (4K lower third ~6 ms)
- [x] Fallback fonts: Noto Sans Arabic + Tifinagh bundled (+201 KB), per-script fallback, licenses packaged; 4K lower third still ~5 ms
- [ ] Arabic-ending lines in tracked styles can wrap one tracking width late (title shrinks slightly instead)
- [ ] More fallback scripts: Hebrew, CJK (large: load on demand), emoji; a heavier Arabic weight to match Inter semibold
- [x] Right-to-left lines mirror the template's default alignment
- [ ] **Compositing in playback** (design done: `docs/design/compositing.md` by GPT-6.3 Astra; waves: 1a fc-render passes · 1b fc-power ceilings · 1c fc-audio lock-free mix kernel · 1d fc-bench dissolve scripts + energy gate → 2 fc-playback plan/evaluator/run cursors → 3a D3D11 `draw_plan` · 3b timeline audio → 4a switch playback · 4b switch export → 5 bench matrix): dissolves, dips, opacity, titles, solid colors, covered layers skipped, incoming clip prepared before a dissolve
- [ ] **Compositing in export** (same compositor) and audio crossfades/gain/fades in the mixer
  - One immutable evaluated frame plan shared by playback and export; direct path for one opaque layer; dedicated two-source dissolve
  - Multi-entry GPU LUT cache (one entry thrashes in a dissolve between two grades)
  - Cursors per source-time run, so a dissolve between two parts of the same file doesn't seek back and forth
  - Mixer: per-sample gain envelopes and crossfades; speed-changed audio is skipped today
- [ ] **App UI** (⏳ wave 1 running: shared pieces, recovery, transport · spec: `docs/design/editing-ui.md` by Claude Fable 5.2, 17 chunks; wave 1 = shared pieces → model edits + generator clips → transition chips, track headers, levels, title editor, recovery): transitions on the timeline, title editor, opacity/gain controls, waveforms on audio clips, generator clip names, notice when edits remove transitions
- [ ] Deliver page wired to export: presets (call `available_presets` off the UI thread, ~0.6 s first time), progress, cancel, queue on battery
- [ ] J/L faster than 1×, reverse playback

**Playback while editing**
- [ ] ⏳ **Owner priority: much smoother, snappier timeline scrubbing and scrolling.** UI half (app UI agent): measure first (stress project 200 clips × 6 tracks), lanes and playhead as separate GPUI views so position updates don't rebuild clips, viewport culling with cached clip layout, optimistic playhead + at most one seek per frame (same-frame moves skipped), smooth trackpad scroll, zoom anchored at the pointer, vertical scroll
- [ ] **Owner priority, engine half** (after the engine review): scrub mode decodes only the target frame (no lookahead fill while paused), stale seeks cancelled inside decode loops, PTS-indexed decoded-frame history, nearest keyframe shown at once while dragging fast then refined to the exact frame
- [ ] Smooth playback during trims, moves, grade drags and J/K/L, with an editing scenario in the bench
  - Live grade while playing: keep decoded pictures, apply the newest grade at present (grade edits invalidate up to 18 queued frames today)
  - Reverse: decode a GOP forward, show it backward
  - 24 fps footage on a 60 fps timeline: reuse unchanged presented pictures instead of re-shading

## App and UI

- [x] GPUI shell with Resolve-style pages (Media, Edit, Color, Deliver) and a Zed-like look
- [x] Command palette, shortcuts from the README, tooltips
- [x] Status bar: power profile, preview quality, decode path
- [x] App name and logo removed from the top bar; sequence name shown once
- [x] No video drawn while minimized or covered
- [x] UI polish: icons, compact timeline with head frames, media grid with day labels, Source/Timeline switch, grouped inspector, color sliders that show what they change, shot strip on Color, Deliver lists real presets
- [x] UI polish review: in-point frames on clips and shots, "Original (proxy being checked)" reasons, narrow-window transport, light-theme contrast ≥ 4.5:1, shot strip no longer copies every clip per redraw; idle window redraws 0 times in 10 s
- [ ] **Rare startup crash: heap corruption (0xc0000374) ~1 s after launch, 2 in ~45 launches.** Not reproduced in 81 more launches (30 under full page heap). Best lead, a confirmed bug: `D3d11Device::new` silently falls back to a device without video support; `open_decoder` then decodes on FFmpeg's own device but still hands GPU textures to the renderer, and `gpu_views` makes views of another device's texture (undefined in the driver, would hit at the first frame ~1 s in). Fix: never mix devices (software or CPU-copy fallback when the renderer's device lacks video), check the texture's device in `gpu_views`, log the fallback, add a test. Tools in `target/tools/crash-hunt/`
- [ ] Thumbnails replaced without GPUI `drop_image` (atlas leak); `convert.rs` transmutes raw ints into FFmpeg enums (UB for unknown values); startup sometimes 5–16 s in the AMD driver while the GPU is busy
- [ ] `hardware_decode_or_clean_fallback` counts 167 frames for C075 vs 166 in the manifest (fails on HEAD too)
- [ ] Timeline can't scroll vertically when tracks overflow
- [ ] On battery, proxies whose check was postponed aren't checked after plugging in
- [ ] Scopes on Color (luma waveform, RGB parade): needs a reduced readback or GPU histogram from the engine
- [x] Clip head thumbnails at each clip's in-point (UI review)
- [ ] Track names ("B-roll", "Music"): needs a name field and edit in fc-timeline
- [ ] ⏳ Recovery bar for autosaved copies at startup (app UI wave 1)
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
- [x] macOS and Linux power, energy and machine-info adapters, reviewed (compile-checked only)
- [ ] Run the Linux and macOS adapters on real machines; confirm `com.apple.system.lowpowermode` with `notifyutil -w` on a Mac
- [ ] Memory pressure on Linux (PSI triggers) and macOS; thermal on Linux
- [ ] macOS: Metal presentation + VideoToolbox import adapter
- [ ] Linux: Vulkan presentation + VAAPI/Vulkan Video import adapter

## Measurement

- [ ] Bench: cold-resolution and pre-resolved variants; trace resolver, decoder preparation and lock waits
- [ ] Energy as idle-adjusted Wh per playback minute and joules per export (the saved "battery" trace ran on AC)
- [ ] Three runs per configuration plus a 10-minute sustained run; acceptance: 4K HEVC 24 fps export >1×, warm seek <80 ms p95, grade response <33 ms p95, A/V drift < 1 frame

## Release

- [ ] Release checks from PLAN.md against `dist/`: clean machine, missing/mismatched DLLs, sleep/resume, battery↔AC during playback, interrupted saves, canceled exports
- [ ] Own minimal LGPL FFmpeg build; ship its notices and source
- [ ] FFmpeg pin expiry: update `scripts/fetch-ffmpeg.ps1` and the CI URL/hash together when the autobuild is pruned
- [ ] 👤 Choose the project license
- [ ] 👤 Decide: ProRes master audio as PCM instead of AAC? Plugged-in frame cache 512 MiB vs the plan's 256 MiB?

## Reviews done

- [x] fc-core · fc-timeline · fc-color · fc-render · fc-catalog · fc-power · fc-platform · fc-gpu-d3d11 · fc-audio · fc-playback · fc-bench · fc-app · fc-waveform · fc-export · fc-export-cli · fc-ffmpeg · fc-media
- [x] fc-timeline (transitions) · fc-titles
