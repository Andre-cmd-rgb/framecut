# Framecut TODO

The live tracker. `[x]` done · `[ ]` to do · ⏳ in progress (who is on it) · 🔍 under review · 👤 needs the owner.

The coordinator keeps this file current as work lands; agents report back instead of editing it. Milestones follow [PLAN.md](PLAN.md); rules are in [AGENTS.md](AGENTS.md). Workflow: implementation agent → one review agent that fixes and commits → done.

_Last updated: 2026-12-18._

**Where we are:** milestones 0–2 essentially done, milestone 3 about half. Missing for a real film: dissolves, titles and layers on screen and in exports, and their UI. The GPT-6.3 Astra performance review (2026-12-17) is folded in below. Its order: protect export files and find the cut stalls, then GPU P010 export and live grading, then AMF texture input and present pacing.

**Stopped for today (2026-12-18, evening).** Agents were told to commit only remotely checked work, leave the rest uncommitted (described in their reports) and stop. Nothing compiles on this PC: everything builds on GitHub (`scripts/remote.sh`), the PC only runs downloaded binaries (`scripts/heavy.sh`, `scripts/run-tests.sh`). To resume:
1. Read the final reports of the agents still finishing at the stop (all stopped cleanly; Astra's scrubbing review left unverified fixes in video.rs, see below) and check `git status` against them before committing anything.
2. On a quiet machine, rerun the cuts benches (24 and 60 fps, 90 s) from a GitHub-built release (one for `8e59f72` is already downloaded: `target/remote-artifacts/release-20261218-184930-8e59f72c-197091`) and re-baseline: today's 60 fps baseline (`cuts-60fps-auto`) came from a noisy run with 3 drops.
3. App lane B (fc-app, one owner at a time): empty first project instead of the demo, separate file/folder import, failures with Retry, identity check on open (`recheck_content`), relink review with fc-catalog's proposals, profile diagnosis in the inspector and media list (blockers 8, 10), plus the scrub intents (`target/coord/scrub-app-adoption.md`: `Transport::scrub`, Dragging while dragging, Settle on release).
4. App lane C: Deliver runs real exports (destination, range, snapshot, progress, cancel, retry, Show in Folder) through `ExportContext::files` (fc-platform ops) with the full protected inventory and the profile export gate; fix the hidden file-name row at 775 px; waveforms on audio clips (blocker 11).
5. Compositing: review 3a (`05107bb`), then 3b (timeline audio through the fc-audio kernel), 4a (playback switches to `plan` + `draw_plan`, live grade mailbox, cursor.rs non-cloning `frame_at` + `release_frames`), 4b (export switches), 5 (bench matrix with the 1d scripts).
6. Scrubbing stages 4–6 after Astra's review (frame history within the surface budget, grades bound at present, keyframe previews). Gemini's quota returns around 2026-12-20 12:00 for performance advice.
7. Then blockers 5 (presentation/shutdown), 6 (strict export decoding), 7 (one timeline-end rule, real-PTS stepping), 12 (GPU and audio diagnostics in the app), and the should-fix list; finally the release gate with real footage.
8. 👤 Owner: enable Windows Sandbox (admin + reboot) for the clean-machine installer test; optional code-signing certificate; project license; BT.2020 clips without a transfer tag: warn (now) or block?

**Done today (2026-12-18):**
- [x] App UI wave 1 (reviewed by Claude Fable 5.2: `6a184f6` seek filter no longer waits forever for a clamped seek, `1c1afe6`+`4934d5e` trim zones only at real edges and scrolling stops at the end, `d980a91` only the user's decision deletes an autosaved copy (+ save-then-continue asks again if edits arrived during the write), `293b587` screen-reader names; idle window 0 redraws in 10 s; open: two instances share autosave names, autosave failures only on stderr, painted clips have no accessibility nodes): `dfafd75` timeline smoothness (1000-clip scrub 30 → 100 fps, timeline share of a scrub frame 10–27× smaller), `b1cece2` drag previews via `Project::preview`, `43166cf` recovery bar (+ autosave no longer overwrites an offered crash copy), `2db1d5f` engine wiring (health, clear, hidden window), `4359a3a` transport. Left: pause background work while at risk (thumbnail/waveform services need a pause hook), ruler timecode entry, window chrome caching
- [x] Fast probe (`152136f`, reviewed by Claude Fable 5.2 `3403d40` against FFmpeg n9.1 source: falls back for discarded streams (chapters), non-reference stream groups and overflowing sample times; 119 extra variant files all equal; Gemini's draft mostly replaced by Claude Opus after Gemini hit its quota): MOV/MP4 probed by replaying what find_stream_info would read (5 MB limit, same decoder options, FFmpeg 9.1 rules), else falls back; identical on all 34 files; 600-clip cold import 14.7–20.2 s → 3.7 s plugged in, 26–37 s → 6–9 s on battery; checked metadata strings. Gemini's lib.rs change (decode-session fallbacks) dropped as untested. Follow-up: fc-catalog tests/footage.rs and common/mod.rs still use build-time paths
- [x] GPT-6.3 Astra (Gemini out): engine plan for scrubbing, cancellation, frame history, keyframe previews and live grades → [docs/design/scrubbing.md](docs/design/scrubbing.md). Landing: stages 1–3 (scrub bench and tracing, scrub intent + cancellation in the engine, FFmpeg cancellation) after the engine fixes, the crash fix (video.rs), app UI wave 1 and bench 1d land; then compositing wave 2; then stages 4–6 (history, present-time grades, keyframe previews)
- [x] Gemini 4 Neon: ranked plan to make GitHub Actions much faster (advice only), implemented by the remote-checks agent
- [x] Export review + blocker 3 (Claude Opus): `87fd68f` publish survives briefly held files, flush before publish, encode thread always joined, LUTs protected; `c37ccbd` thread split capped at 16 decode threads; `ed5a8b4` gain pool waits for workers while unwinding; `f21dcc0` fc-platform `create_held`, `rename_no_replace`, `FileId`; `4f0ea8e` temp file held until publish, atomic no-replace publish, full protected inventory by file identity, cancel right before publish, export stops on frozen pictures naming clip and times; `12f746e` encoder checks serialized with a 30 s worker timeout (the CI deadlock). Pending local runs (GitHub-built binaries): fc-export footage/GPU tests with C075, a real `framecut-export` cuts export, writer tests on this machine's encoders. Open: strict video decoding (`video.rs:347`, after the crash fix and scrubbing's `DecodeControl`), early-ending sound exported as silence, app wiring of file ops + inventory, sweep of crashed temp files, exFAT publish on Linux/macOS, flaky? `engine::tests::a_sink_that_cannot_step_down_is_asked_once` failed once on Linux at HEAD
- [x] GPT-6.3 Astra review: timeline chunk 2 (`fd9081c` timing sample, `526c53e` rejected generator placements no longer consume IDs, `b987877` linked ripples across split cuts, slides trimming their own partners, ripples jumping stationary clips; conflicts return `RippleConflict`) and the P010 shader (`dc63da5` full-range chroma endpoint rounding, layout validation, odd-size padding; 3,356,840 P010 words equal to the CPU mirror on the GPU). J-cut: refuse a ripple that would silently change a downstream picture/sound offset when linked selection is off (coordinator adopts this default; owner can overrule)
- [x] Startup crash + blocker 4 (reviewed: `f20fa3c` `GpuDevice` is an unsafe trait too; `1fa1b27` decoder textures need SRV bind flags and one sample; `f462d7a` WER per-user dumps go to %LOCALAPPDATA%CrashDumps (HKCU ignores DumpFolder/Count), `is_own_dump()`, registry test opt-in. fc-diag must filter dumps with `is_own_dump`): `6499e60` frames stay on the GPU only from the renderer's own device (else CPU copy/software with a reason), checked color-tag conversions; `86af1fb` foreign textures refused; `084dd3d` `unsafe trait GpuSurface`, texture/plane/pitch checks, hw handles from `data[3]`; `291c176` codecpar color tags; `2c630fa` opt-in WER crash dumps (HKCU); `3825162` C075 double frame fixed (cold HW rejection re-emitted frame 0). Device mixing was real but 300 fresh devices all had video support here, so the crash cause is still unknown: crash dumps are the way to catch it. Pending local runs: C075 PTS test, GPU tests, 24 fps bench
- [x] Compositing 1c (`0c5f6c4`, reviewed `498e859`, `04d2294` failed reopen gives the clock back to the old stream: ring word counts retractions so a stale claim fails after flush+refill (ABA); ring capped at 2^22 frames; open: failed reopen keeps the new stream's clock base — flush the old feeder on error): lock-free device callback with generation-tagged clock, reclaimable SPSC ring, mix kernel with envelopes and exact sample placement, one final `limit()`, slot rings; zero allocations per mix
- [x] Remote checks (`143a0f8`, `2b9afd7`, `e28d4eb`; Gemini advised, Opus built): `scripts/remote.sh -- <paths>` checks HEAD + those paths on a GitHub Linux runner (Windows for Windows-only crates or `--windows`) in ~2–3.5 min for ~3 billed min, 80 billed min/day budget (GitHub Pro: $18/month included compute, ~$12.6 left for Dec 18–31 on 2026-12-18; pushes to main batched). CI: Linux + Windows only, nextest (hung tests killed at 2 min), Windows timeout 25 min, lld-link, cached apt. Reviewed (`0983927`: bounded waits at one API call per 20 s, every run billed in the ledger, stale `check/*` branches pruned, absolute paths, root files check all crates, cfg(windows) note, fc-gpu-d3d11 macOS cross-check). Known: the budget is a soft cap; final Windows programs are linked only by packaging. Follow-ups: serialize or time-limit `encode.rs` `verified()` (two concurrent H.264 encoder probes deadlocked a Windows runner for 75 min), delete the old macOS caches (~1 GB) and stale Windows caches
- [x] GPT-6.3 Astra: production-readiness audit → [docs/production-readiness.md](docs/production-readiness.md); blockers folded into "Production readiness" below. Export reviewer also takes blocker 3 + strict export decoding; crash agent also takes blocker 4 + the C075 frame-count lead
- [x] fc-diag (`780d371`, lock entry `2bb3951`, reviewed `ddbf6b8`; `788a223` crash-dump folders need the app's filter: 14 fixes — marker race, no-lock file systems, rotation with held files, full-disk recovery, exact zip limits + UTC time field, dumps size-checked before reading, user name redacted by default; app must call `end_session` on WM_ENDSESSION and `bundle()` off the UI thread): non-blocking `log` backend with rotation, per-session crash markers and panic reports, redacted diagnostic zip; app wiring in the agent's report (main.rs start, end_session on quit, "Help: save diagnostic report…", crash notice at start). CI crate lists being updated by the remote-checks agent
- [x] Windows installer (`7f9ed33`, `42a4594`, `91249a6`; reviewed `40bda41` + `2c7fee6`: installs only into empty folders or real installations and refuses profile/Documents/Desktop/Program Files, removes only its own work folders, uninstall/repair only act on real installations, updates never overwrite unlisted files, never follows links, honest rollback failure, app DLLs load only from app and System32, wider import scan, never takes over another program's .framecut type; 19/19 here, nothing left behind): one-file per-user setup (no admin, HKCU association + Add/Remove entry, in-place update with rollback, manifest-only uninstall, offline repair), launcher that explains missing/changed/unloadable DLLs and early crashes, package.ps1 builds it on GitHub (62 MB). 14/14 + 15/15 checks here. 👤 Enable Windows Sandbox (admin + reboot) for the clean-machine test; 👤 a code-signing certificate (SmartScreen). Follow-ups: AppUserModelID, fc-app as a GUI-subsystem exe, ship GPLv3 text with FFmpeg's LGPLv3
- [x] Media integrity (`5afdd26`, reviewed `843e236`; `784ffb3` clips bounded by measured picture times when they disagree with the declared duration (MKV), `3511e72` fc-catalog tests run from archives (103/103 here): same bytes = same source regardless of probe, old records re-probed instead of upgraded, saving keeps identities, overlapping relink roots deduplicated): source identity (size, duration, layout, creation tag, first/last 64 KiB), ranked relink proposals that never offer a different file, profile diagnosis Known/Assumed/Unsupported with an export gate; app wiring listed in the agent report (the app must not save a Changed source's identity until the user accepts it). Footage runs pending; owner choice: BT.2020 clips without a transfer tag are assumed Apple Log with a warning, not blocked
- [x] Compositing 1d (`a9e1088`, reviewed `f48a00f`: exact frame-check pairing by reported frame index, battery-rail energy needs ≥ 60 s, failed runs keep baseline traces, atomic summaries, AC/battery and edit runs never compared, fractional-rate labels): bench scripts dissolves/same-file/dips/titles/opacity/mixed-rate/handles/film with hard-cut controls, per-present frame checks, idle-subtracted energy per named rail, failed runs never overwrite baselines. Bench runs pending GitHub-built binaries
- [x] README screenshots redone with synthetic test footage (`fb10190`), repo public (history kept, owner). On the way: the app at HEAD crashed on every launch since `6bc8aac` (text-field Ctrl+A/C/X/V bindings gpui 0.3 rejects), fixed in `73d1952`. Seen: Deliver's output file-name row is hidden behind the Export button at 775 px height; audio clips show no waveforms
- Owner (2026-12-18): NOTHING compiles on this PC (hot, loud, unusable). Done (`bcb8394`, `179de08`, `bd1bdd1`): `scripts/remote.sh --artifact release|tests|package` builds on GitHub and downloads; `scripts/run-tests.sh` runs nextest archives here; heavy.sh refuses cargo and runs downloaded programs one at a time at Idle priority with 2 threads; scripts parse fully before running. A no-compile guard (target/coord) also stops stray rustc. Repo made PUBLIC (free runners, no daily cap); old screenshots removed (`87a2b48`), new ones with synthetic footage coming. Engine fixes A/B to redo with GitHub-built binaries.
- Owner (2026-12-18): goal is production ready; CI on Linux and Windows only (no macOS runners; the Linux cross-check for macOS stays); compiles go to GitHub where possible; the PC is free for UI tests through `scripts/screen.sh`
- [x] Engine review fixes landed (`003405d`): interleaved A/B of GitHub-built benches — fix never worse (24 fps max late 1.1/0.6 ms vs base 1.4/69 ms; 60 fps 9.3/6.7 vs 11.4/8.4 ms), 0 drops/underflows
- 🔍 Scrubbing engine stages 1–3 (Astra's review stopped mid-way: fixes UNCOMMITTED and unverified in `crates/fc-ffmpeg/src/video.rs` (interrupt-callback lifetime, masked interruptions, unsent packets/frames kept across cancel, cancelled first-frame verification never a HW rejection, PTS lower bound before carrying on backward) — resume with `scripts/remote.sh --windows -- crates/fc-ffmpeg/src/video.rs` + footage archive, then commit; still open: decode publication checks cancel before the state lock (stale preview), draws can report obsolete positions after seek/pause, queued previews survive a same-target Settle, shutdown leaves the opener run generation valid, scrub bench counts coalesced requests as previews and estimates release times, duplicate-PTS recovery): `aed5235` interaction trace + `--script scrub`, `2e0e63f` `Engine::scrub(time, SeekIntent)` with previews and cancellation generation, `1fa9ce6` cancellation inside FFmpeg (packet loop, preroll, AVIOInterruptCB), `b6e888a` cut-short seeks carry on toward a nearby target. Proxies: drag preview gap p95 199 → 73 ms, stale decodes 289/2880 → 2/3000, release-to-exact p95 ~23 ms. Originals (software 4:2:2): settle still 300–500 ms → stages 4–6. App adoption notes in target/coord/scrub-app-adoption.md. Cuts benches need a quiet-machine rerun
- [x] Compositing wave 2 (reviewed by GPT-6.3 Astra: `6f8bf9d` source/LUT identity collisions, stale pictures after relink, duplicate requests; `c6ffb90` queue sizing, held-surface accounting, overload recovery, opener replies, prewarm deadlines; `dbb821b` title batches over 32, eviction, resize; `2ab95db` partial relinks, overload vs gaps; 25 plan tests): `43359c2` program, evaluator, run cursors in one ledger, prewarm horizon, title preparation (plan module; engine unchanged until 4a); `2c6bff9` build fix after a race with scrub stage 1 (`aed5235`). Cuts 24 clean; 60 fps inconclusive on a busy machine (3 then 164 drops with the same binary; plan isn't called yet) — rerun quiet. Wanted in cursor.rs for 4a: non-cloning `frame_at`, `release_frames()`, DecodeControl in frame_at; health queue capacity from `pool.queue_depth()`
- [x] App lane A (`e86da57` saves, `39dc65d` recovery, `d3f7ffb` diagnostics, `c7b486b` Windows polish; reviewed by Claude Fable 5.2: `0bdd780` Windows session end writes the recovery copy before closing, quit/open/restore wait for a save in flight, autosave races, renames never replace, UI-thread file checks moved off; `41d4e9b` measurement output safe without a console; `846469d` a running instance's recovery copies aren't offered or discarded by another (session lock). Open: `eprintln!` in fc-platform/fc-playback/fc-gpu-d3d11 never reaches the log; fc-catalog `import_files` proxy lookup on the UI thread; crashed saves leave `*.tmp`; a real sign-out test): safe save/load wiring (`save_with`, `load_file`, PlatformFs), recovery copies owned by project id + revision, fc-diag logs/crash notice/diagnostic report, opt-in crash dumps, AppUserModelID, GUI-subsystem release exe (blockers 1, 2, should-fix 5)
- [x] commit.sh guard (`33f3bc3`): refuses code commits without a passing remote check of those exact contents, or when the committed crates or their dependencies changed on main since the check; docs-only commits warn; `--no-check` to override
- 🔍 Compositing wave 3a (`05107bb`, needs review): compositing shaders compiled by fxc, `prepare_plan`/`show_plan`/`target`/`set_on_target_change` on Viewer and OffscreenSink, `export_target` + `begin_plan_rgba16` for export, two upload sets, two resident LUTs, one title upload per image; 31/31 GPU tests on the 780M (single group 0.09/1023, layered ≤ 1/1023, footage dissolve p99 1.69/255), cuts 24/60 no regression. Left: real device-loss test, completion events for viewer/offscreen (4a), CPU mirror modelling half-float truncation
- Next app lanes (fc-app is one owner at a time): B first run + import + relink + profile diagnosis (blockers 8, 10); C Deliver runs real exports with file ops and protected inventory (11); D scrub intent adoption and editing UI chunks (transitions, titles, levels)
- [x] On-device test runs from GitHub-built archives: fc-gpu-d3d11 19/19 on the real GPU (direct-path pixels match after the shader split), fc-ffmpeg 39/39 (C075 166 frames, AMF writers), fc-catalog 103/103 (identity ~0.5 ms per clip, 9-clip cold import 78 ms), fc-render 58, fc-color 71. Test-helper paths fixed (`323adf3`, `3aae03e`): fc-export 5 C075 footage tests and fc-waveform 14/14 incl. real clips now run here (61/61). Left: no real-footage test of the frozen-picture rule; `fc-export-cli/src/main.rs:162` uses the compile-time manifest dir
- [x] Compositing 1a (`37a9d67`, reviewed by Claude Fable 5.2 `e204fc0`: LUT output clamped before blending; 8 layers through the half-float accumulator within 2/1023; titles 1:1 kept; open: dithered matte vs undithered direct clear (design call), `Renderer::draw` should use `place()` in 3a, odd-size chroma shift predates; GPU runs pending): composite.wgsl (single/dissolve/dip groups, titles, solids, premultiplied Rec.709 over black, one finish), `passes()` without allocation, CPU mirror, direct path bit-exact on the CPU; 3a contract in fc-render docs. GPU run pending
- [x] Project safety (`30f362b`, reviewed `abc256f`; follow-ups `1bc0076` ripple delete moves J-cut partners, `f0232c5` `try_add_sequence` refuses rates above i32::MAX (`add_sequence` still panics — make it return Result once fc-app/fc-playback are free): a damaged project never overwrites a good `.bak`; damaged UTF-8 projects can be saved over; other JSON never replaced; out-of-range media durations load as unknown; UTF-16 reported as text. Follow-ups: RippleDelete with linked J-cut sound starting inside the deleted clip is refused (safe) — make it move partners like ripple trims; frame-rate parts above i32::MAX in `add_sequence`; app shows `TooComplex` and blocked-target errors): `save_with` (.framecut only, never replaces a non-project, exclusive temps, `.bak`, re-check before rename, `Expect` + typed errors, `SaveFs` for fc-platform), `load_file` with limits (64 MiB, counts, `MAX_TIME` 2^26 s), J-cut `BreaksSync`, format 1.3 `ProjectId` + `revision()`. App wiring listed in the agent report (blockers 1, 2, 6 app halves)
- P010 D3D11 wiring is cut from v1 (audit).

## Production readiness

The owner's goal (2026-12-18) is production ready. Astra's audit ([docs/production-readiness.md](docs/production-readiness.md)) says hold the beta; its release gate: clean Windows install → import iPhone footage and music → ten-minute film with linked cuts, dissolves and titles → grade → interrupt and recover → relink moved footage → export twice → decode both independently, originals unchanged. Blockers, in its order:

- [x] 1. (app wiring `e86da57`, reviewed `0bdd780`) Project saves can overwrite footage: `.framecut` only, real destination confirmed, sources/proxies/LUTs refused, exclusive temp files (fc-app, fc-timeline)
- [x] 2. (app wiring `39dc65d`, reviewed `0bdd780`, `846469d`) Save/Quit/recovery lossless: no continuation over newer edits, unique recovery copies, `.bak` recovery, autosave failures shown (fc-app)
- [x] 3. Export publication (`4f0ea8e`, `f21dcc0`, reviewed `e399642` `3e75e80` `ddcfbbd`: publish through a checked handle (`rename_checked`) so nothing swapped in can be published; stuck encoder checks make all hardware encoders unavailable until they return; 3:2 pulldown and end-of-source tolerances; app wiring pending): handle kept through encoding, atomic no-replace publish, full protected-file inventory, cancel to the last moment (fc-export, fc-ffmpeg writer)
- [ ] 4. Startup crash and unsafe boundaries: device checks, typed/unsafe surface contract, checked plane extents and strides, checked metadata strings and enums, crash dumps (fc-gpu-d3d11, fc-ffmpeg, fc-media)
- [ ] 5. Presentation and shutdown: one swap-chain owner, no UI-thread blocking on present, device removal, DPI/sleep/minimize stress (fc-gpu-d3d11, fc-playback)
- [ ] 6. Damaged projects and incomplete renders: bounded loading, checked frame math, strict export decoding, no frozen-film exports (fc-timeline, fc-ffmpeg, fc-export)
- [ ] 7. Exact timing: C075 167 vs 166 fixed (`3825162`, pending its footage run), one timeline-end rule, real-PTS stepping (fc-ffmpeg, fc-app, fc-playback, fc-export)
- [ ] 8. First run, import and relink: empty project instead of the demo, file and folder import separately, failures listed with Retry, source identity and relinking (fc-app, fc-catalog)
- [ ] 9. Editing and audio workflow: audio-only media, track targeting, compositing in playback and export, envelopes and speed-changed audio (fc-app, fc-playback, fc-export, fc-audio)
- [ ] 10. No silent color changes: input-profile choice, HDR flagged, grade/LUT preflight, LUT relink (fc-app, fc-playback, fc-catalog)
- [ ] 11. Deliver runs a real export job: destination, range, snapshot, progress, cancel, retry, Show in Folder (fc-app)
- [ ] 12. Windows installation (installer + launcher in review; GPU/audio diagnostics in the app still to do): per-user installer with upgrade/uninstall, launcher that diagnoses missing DLLs, GPU and audio diagnostics instead of silent fallbacks (scripts, fc-app)

Should-fix: thumbnail memory and atlas leak · stale-seek cancel and frame history · keyboard/focus/accessibility · undo coverage · logs, crash dumps and a diagnostic bundle · real-device regression gate. Cut from v1: P010/AMF export acceleration, reverse and fast shuttle, speed ramps, scopes, HDR delivery, macOS/Linux releases, generated proxies.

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
- [x] Hidden window: no decode or draw, clock and sound continue; decoders released on timeline change and `Engine::clear()`
- [x] At-risk health with hysteresis; preview steps down to 2/3 (≤720 lines) on repeated trouble, full quality on pause (pausing background work comes with the shared budget)
- [x] Edits during playback keep queued frames that look the same; audio re-mixed and swapped in without a lock
- [x] 60 fps present hitches: D3D11 lock contention with decoders → decode-side flush, render lead. Bench now 24 and 60 fps: 0 dropped, 0 underflows, 0 hitches
- [x] Cut stalls fixed: next clip resolved on the opener once per boundary, compatible idle decoder reused, `resolve_ms` traced
- [x] Audio: lock-free swap of queued audio, contention counted apart from underruns; last picture held to the sequence end so its sound plays out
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
- [x] Probe without `avformat_find_stream_info` when headers suffice (`152136f`, `3403d40`)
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
- [x] **Owner priority: much smoother, snappier timeline scrubbing and scrolling.** UI half done (`dfafd75`, 1000 clips 30 → 100 fps) (app UI agent): measure first (stress project 200 clips × 6 tracks), lanes and playhead as separate GPUI views so position updates don't rebuild clips, viewport culling with cached clip layout, optimistic playhead + at most one seek per frame (same-frame moves skipped), smooth trackpad scroll, zoom anchored at the pointer, vertical scroll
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
- [x] `hardware_decode_or_clean_fallback` C075 frame count: 166 on cold and warm sessions after `3825162` (run here from a GitHub-built archive)
- [x] Timeline scrolls vertically when tracks overflow (`dfafd75`)
- [ ] On battery, proxies whose check was postponed aren't checked after plugging in
- [ ] Scopes on Color (luma waveform, RGB parade): needs a reduced readback or GPU histogram from the engine
- [x] Clip head thumbnails at each clip's in-point (UI review)
- [x] Track names in headers (`19a14da`, `dfafd75`)
- [x] Recovery bar for autosaved copies at startup (`43166cf`)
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
