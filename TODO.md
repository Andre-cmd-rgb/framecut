# Framecut TODO

The live tracker. `[x]` done, and tested where a test can reach it (the test is named where it isn't obvious; how the window itself looks and behaves was only looked at) · `[ ]` to do · 👤 needs the owner: a real graphics card, screen, sound output, footage, battery, certificate or a decision.

The coordinator keeps this file current as work lands; agents report back instead of editing it. Milestones follow [PLAN.md](PLAN.md); rules are in [AGENTS.md](AGENTS.md). Workflow: implementation agent → one review agent that fixes and commits → done.

_Last updated: 2026-12-23. Every item was checked against the code and its tests, not against commit messages._

**Where we are:** the app makes a whole film: import, cut, dissolves, titles, levels, grade, recover, relink, export. Of the 12 release blockers in the [audit](docs/production-readiness.md) 10 are closed. Two are open: the cause of the rare startup crash was never found (4), and the installation needs a clean machine and a signature (12). What is left before a first release is mostly checking on real hardware, which only the owner can do.

## Before a first release

Ordered by how much it would hurt a user.

- [ ] **Rare startup crash** (heap corruption 0xc0000374 about 1 s after launch, 2 in ~45 launches in December, never reproduced since). **The cause was not found.** Two independent readings of our unsafe code and of most of what GPUI, cpal and FFmpeg run at startup found no defect that explains it. The best lead then (the renderer made views of textures of FFmpeg's own device) can't happen any more: the decoder and the renderer both refuse it (`frames_may_stay_on_gpu`, `another_devices_texture_is_refused_not_drawn`), but nothing proves that was it. Valgrind finds nothing in the audio and FFmpeg tests on Linux. The AMD driver can't be checked by reading. `scripts/startup-stress.ps1` starts the packaged app many times, the last ones under page heap; the package check does it 30 times without a graphics card, 8 of them under page heap; the first run, at `fe07092`, had 30 clean exits
  - 👤 On the laptop with the AMD graphics, plugged in, Framecut closed, in a Git Bash started as administrator, with a project that starts with footage. It takes up to an hour, opens windows, leaves the project and Framecut's settings alone, and puts Windows' crash settings back at the end:
    ```
    scripts/remote.sh --artifact package
    powershell Expand-Archive target/remote-artifacts/package-<id>/Framecut-windows-x64.zip target/stress
    scripts/screen.sh powershell -ExecutionPolicy Bypass -File scripts/startup-stress.ps1 -Dir target/stress/Framecut -Project '<project>.framecut' -Work target/stress/work -Launches 100 -PageHeap 40 -LimitSec 3600 -FullDumps
    ```
    The last line says PASS or FAIL; the log and crash dumps are in `target/stress/work/out` (whole-memory dumps hold pictures and paths: keep them private). At December's rate 100 clean launches would be luck in 1 of 100 tries. If the window is closed in the middle, the script's header says what to put back
- [ ] 👤 The whole app on the real screen and graphics card: see [Only the owner can check](#only-the-owner-can-check). The tests that draw run on GitHub's Windows machine with a software renderer (WARP); they passed at `45c3c50`
- [ ] 👤 **Before 31 December 2026:** Actions > Mirror FFmpeg > Run workflow (once the workflow is on `main`). The pinned FFmpeg build is deleted from its release page then, and without the copy nothing can be built any more. Fallback: pin December's last build, which is kept for two years ([third_party/README.md](third_party/README.md))
- [ ] 👤 Installing on a clean Windows machine, and a code-signing certificate: without one Windows warns about an unknown publisher
- [ ] Own minimal LGPL FFmpeg build, before a public release
- [ ] 👤 Choose the project license, before a public release

## Only the owner can check

Nothing compiles on the owner's PC: `scripts/remote.sh --artifact release` (or `package`, `tests`) builds on GitHub and downloads the programs. `<id>` is the folder it prints.

- [ ] 👤 The app on the real screen: playback, 100–200% scaling, moving between monitors, minimize, sleep and wake, closing while grading; tooltips and menus over the video; title guides (gone while playing); two pictures while rolling and slipping 4K clips; a tool let go outside the window; media dragged from the source viewer's picture onto a track, and the label at the pointer over the video; the screen stays on while a film plays and may turn off once it is paused
- [ ] 👤 Windowed bench with the real display and battery energy, unplugged: `scripts/with-ffmpeg.cmd target/remote-artifacts/release-<id>/framecut-bench.exe --script cuts --fps 24 --seconds 90` (then `--fps 60`). On a machine that builds: `cargo run --release -p fc-bench -- --script cuts --fps 24 --seconds 90`
- [ ] 👤 Headless benches on a quiet machine against the saved traces: `scripts/heavy.sh --exclusive scripts/with-ffmpeg.cmd target/remote-artifacts/release-<id>/framecut-bench.exe --headless --script cuts --fps 24 --seconds 90` (then `--fps 60`; the saved 60 fps baseline came from a noisy run)
- [ ] 👤 GPU and footage tests on the real graphics card: `scripts/remote.sh --artifact tests --crates "fc-gpu-d3d11 fc-ffmpeg fc-export fc-catalog fc-waveform"`, then `scripts/run-tests.sh target/remote-artifacts/tests-<id>`. Clips C075 and C076 matter most: C075 must give 166 pictures
- [ ] 👤 One export with each preset on the real hardware encoder; compare a graded clip on the PC and the iPhone
- [ ] 👤 An export to a card or stick formatted as FAT32: over 4.3 GB it must be refused before it starts
- [ ] 👤 Unplug and plug in during playback and with an export waiting for power
- [ ] 👤 Sound: unplug the output while playing, plug it back in; play for ten minutes and watch lips
- [ ] 👤 Sign out of Windows with unsaved changes: the next start must offer the copy
- [ ] 👤 The Apple LUT comparison (needs an Apple Account to download `AppleLogLUTsv1.zip`): `scripts/remote.sh --artifact tests --crates fc-color`, then `FRAMECUT_APPLE_LOG_LUT='C:/full/path/to.cube' scripts/run-tests.sh target/remote-artifacts/tests-<id> --no-capture compare_with_apples_lut`
- [ ] 👤 Enable Windows Sandbox (admin and reboot), then `scripts/remote.sh --artifact package` and `scripts/screen.sh powershell -ExecutionPolicy Bypass -File scripts/sandbox-test.ps1 -Dist target/remote-artifacts/package-<id>`: install, repair, update and uninstall on a clean Windows
- [ ] 👤 Decide: ProRes master audio as PCM instead of AAC? Plugged-in frame cache 512 MiB instead of the plan's 256 MiB? BT.2020 clips without a transfer tag: warn (now) or block?

## Production readiness

The audit of 2026-12-18 ([docs/production-readiness.md](docs/production-readiness.md)) said to hold the beta; each blocker there has a dated status. Its release gate: clean Windows install → import iPhone footage and music → ten-minute film with linked cuts, dissolves and titles → grade → interrupt and recover → relink moved footage → export twice → decode both independently, originals unchanged. From import to export it is a test now (`fc-app/src/film_test`, with footage made for it). Every round makes a short film and exports it whole and in part; the ten-minute one, exported whole twice, runs only on request. Interrupting and recovering have tests of their own (`fc-app/src/project_file.rs`).

- [x] 1. Project saves can't overwrite footage
- [x] 2. Save, Quit and recovery are lossless
- [x] 3. Export publication never replaces what the user didn't mean
- [ ] 4. Startup crash: the unsafe boundaries are checked, the cause isn't proven
- [x] 5. Presentation and shutdown (👤 not yet stressed on a real screen)
- [x] 6. Damaged projects and incomplete renders
- [x] 7. Exact timing (👤 C075 to be confirmed on the real graphics card)
- [x] 8. First run, import and relink
- [x] 9. Editing and audio workflow
- [x] 10. No silent color changes
- [x] 11. Deliver runs a real export job
- [ ] 12. Windows installation: built, and tested on GitHub's fresh Windows machine; 👤 a clean Windows as people have it, and the signature

Should-fix, all closed in code except the last: thumbnail memory · stale-seek cancel and frame history · keyboard, focus and names · undo coverage · logs, crash dumps and a diagnostic report · 👤 a regression gate on the real device. Cut from v1: P010/AMF export acceleration, reverse and fast shuttle, speed ramps, scopes, HDR delivery, macOS/Linux releases, generated proxies.

---

## Milestone 0 — Foundations

- [x] Cargo workspace, one crate per module
- [x] Standalone: no dependency on other apps' code or tools
- [x] Pinned prebuilt LGPL FFmpeg 9.1 with checksum (`third_party/ffmpeg.pin`)
- [x] Test media manifest: 9 iPhone clip pairs + Cinema Teal LUT (`testdata/`)
- [x] Trace format and the playback bench (`framecut-bench`) with regression checks
- [x] `AGENTS.md`: rules, crate table, how to test
- [x] CI on GitHub: tests and clippy -D warnings for every crate on Linux and Windows (WARP for the GPU tests), macOS cross-check, package
- [x] Queue for heavy commands (`scripts/heavy.sh`), screen lock (`scripts/screen.sh`), checks on GitHub (`scripts/remote.sh`), guarded commits (`scripts/commit.sh`)
- [x] Windows packaging with a static C runtime and only the needed FFmpeg DLLs, one-file setup, launcher, repair and uninstall ([docs/installer.md](docs/installer.md))
- [x] Portability checks for macOS and Linux (`cargo check-portable`, `check-portable-linux`)
- [x] Rotating logs, crash notice, opt-in crash dumps, redacted diagnostic report (fc-diag)
- [ ] Reports hide names and paths; about 1 in 200 random, very odd paths still showed a part (a lone bracket in a bracketed path)
- [x] Actions written by others are pinned to a commit (GitHub's own stay on a version)

## Milestone 1 — Playback and power

- [x] Probe and decode with FFmpeg in process (no `ffmpeg.exe`); fast probe for MOV and MP4
- [x] D3D11VA hardware decode on the renderer's own device, frames sampled with zero copies
- [x] Software fallback with a reason (4K HEVC 4:2:2 originals on the 780M)
- [x] Second codec through the same interface (H.264, ProRes)
- [x] Exact rational timeline timing; 60 fps on 24 fps; fractional rates
- [x] Viewer: child window with its own flip-model swap chain; the UI thread never waits for a draw; a lost device is replaced
- [x] Audio output and audio clock (cpal/WASAPI), device-loss recovery, silent fallback clock, clock handoff when the first sound is added or the last removed
- [x] Decoder reuse across clips of one format, never with another clip's colors or parameter sets; next clip prepared on its own thread
- [x] Power policy (efficient in both states) with live Windows notifications, battery energy reading
- [x] Hidden window: no decode or draw, clock and sound continue
- [x] The screen stays on while a film plays in a visible window, and only then (`the_screen_stays_on_only_while_a_film_is_watched`)
- [x] At-risk health with hysteresis; preview steps down on repeated trouble and says so when frames are still dropped; waveforms wait meanwhile
- [x] Playback beside an export it can't stand settles: the export is held back longer each time (`others_who_come_back_too_early_come_back_later_each_time`)
- [x] Edits during playback keep queued frames that look the same; sound re-mixed and swapped in without a lock
- [x] Seeks cancelled inside decoding, history of decoded frames, grades bound at present
- [x] Two rotating upload textures for software frames
- [x] Energy in `fc-bench`: named rail, idle subtracted, never compared across rails
- [x] Playback, export, imports, thumbnails and waveforms share the CPU, playback first, and take their new share while they run (`fc-app/src/work_shares.rs`, `fc-export/tests/film/shares.rs`). 👤 Not tried with a real graphics card: play beside an export and watch for dropped frames
- [ ] An export started on battery keeps its small software encoder after plugging in; its decoders and turns do follow
- [ ] FFmpeg decoders on a private D3D11 lock (renderer lock wait 0.7 ms vs 3.1 ms)
- [ ] Occasional 6–8 ms driver `Flush` spikes
- [ ] First-use hardware decoder creation still costs 20–40 ms on a new format at 60 fps
- [ ] Present pacing: wake with a measured render lead; frame-latency waitable swap chain; DXGI present statistics for real displayed cadence
- [ ] Renderer draw lock also covers parameter building and LUT work: move CPU work outside it
- [ ] 👤 Tune at-risk thresholds on battery

## Milestone 2 — One graded shot

- [x] Input profiles as data: Apple Log and Rec.709, suggested from camera metadata, chosen by the user, kept with the project
- [x] Grade shader written once (WGSL → HLSL; MSL and SPIR-V checked), CPU mirror and reference agree
- [x] Exposure, white balance, contrast, saturation; `.cube` LUTs incl. camera-log LUTs, with strength; highlight roll-off
- [x] Pixel shapes, also those only the container gives, and odd sizes (`wide_pixels_and_odd_sizes_keep_their_shape`)
- [x] Color tab: sliders, LUT picker, before/after, one undo step per drag; a missing LUT is named and replaced everywhere
- [x] Project save/open (atomic, versioned), autosave to a recovery copy
- [x] The recovery copy holds title text still being typed; replacing a project asks about it first (`an_autosave_holds_the_text_being_typed`; the question itself was only tried in the app)
- [x] Export: 4K HEVC 10-bit, 1080p H.264, ProRes 422 HQ; encoders verified by test encodes; validated by probing before publishing
- [x] Export checks the whole job first and reports every problem at once: media, LUTs, layers, folder, free space, largest file the disk takes
- [x] Damaged or cut-off originals stop the export and are named with the time
- [x] Finishing an export no longer writes the whole file again: the index has its room at the front from the start (`fc-ffmpeg/src/writer.rs`)
- [x] Exported sound is what was mixed: two faults of FFmpeg 9.1's AAC encoder are avoided, noise shaping that garbled about 20 ms now and then, and soft stereo that was dropped (`fc-ffmpeg/tests/writer.rs`). Measured, 👤 not listened to
- [ ] Where a pure tone stops at once, exported AAC is rough for about 20 ms; hard-cut real sounds don't show it
- [ ] FFmpeg 9.1's AAC encoder has a known endless loop (its ticket 25580, fixed after 9.1): never met in 100,000 tries with our settings. Update FFmpeg when a release has the fix
- [x] One thread budget for decoding and encoding; stage times in `framecut-export`
- [x] Apple Log verified against Apple's formula over every code (`fc-color/tests/apple_log.rs`)
- [ ] Super-whites (codes 941–1023, up to +7 stops) show as plain white in the neutral view: consider reaching display white at the top code
- [ ] Apple Log 2 (iPhone 17 Pro): same curve, Apple Wide Gamut primaries; needs its own input profile
- [ ] Highlights and shadows, a luma curve
- [x] Copy a grade to other clips (Alt+C, Alt+V), and reset it (`fc-app/src/grade_copy.rs`)
- [ ] Later (cut from v1): P010 conversion on the GPU and textures handed to AMF directly. The shader and its CPU mirror exist (`fc_render::CONVERT_WGSL`), nothing uses them

## Milestone 3 — Assemble a film

**Media**
- [x] Import files and folders separately, clips appear as probed, failures listed with Retry, imports can be stopped
- [x] Sources known by content: relinking, replaced files, copies; one undo step
- [x] Photos, album covers and files whose pictures can't be shown are refused with the reason, and folders skip photos quietly (`photos_are_refused_unless_the_project_has_them`, `a_cover_is_no_picture_to_edit`). Projects keep photos they already have
- [x] Mirrored recordings are upright, and a recording can start long before its first keyframe (`mirrored_pictures_stay_upright`, `a_recording_can_start_long_before_its_first_keyframe`)
- [x] Sound from MKV and WebM files is exact to the sample after every seek, and Opus is right from the first one (`a_seek_in_matroska_lands_on_the_sample`); Vorbis stays within half a millisecond (`vorbis_in_matroska_is_where_the_container_says`)
- [ ] Uncompressed sound in an MKV whose blocks differ in length (1601 and 1602 samples, copied from an NTSC MXF) can be about a millisecond off in the first seconds: `on_grid` in `fc-ffmpeg/src/audio.rs` expects one length. Read in the code, not measured
- [ ] Photos as clips. HEIC was only tried with a relabelled AVIF
- [ ] ProRes 4444 with transparent parts is refused; a GIF of one frame gets that reason instead of the one for photos
- [ ] A MOV cut right after its header still imports with no length
- [ ] A camera proxy of another take with the same name and the same length passes the check
- [x] Files that were only half copied are marked, explained and named by an export (MOV, MP4 and WAV; `fc-ffmpeg/tests/cut_off.rs`)
- [x] Files cut without encoding export whole, half-copied MXF files say so, and lost pictures in the middle stop an export (`fc-ffmpeg/src/gaps.rs`, `cut_off_tests.rs`)
- [ ] Half-copied files, what is left: fragmented MP4s cut between fragments, H.264 in MXF, and MKV and TS files aren't marked in the browser (an export stops at the damage, or uses what is there); with B-frames the end can be named up to 8 frames early, never late; when more than half a second of sound is missing, using the whole clip is refused until it is trimmed
- [ ] MKV, TS and WebM files with a variable frame rate are refused by an export
- [x] Verified camera-proxy pairing from packet timestamps, during the import, on battery too (`a_proxy_is_checked_by_its_import_on_battery`)
- [x] Thumbnails within a memory limit; replaced ones leave the graphics memory
- [x] Waveforms with a power-aware background service
- [x] Caches on disk stay within limits: thumbnails 1 GiB, waveforms 2 GiB, probes 256 MiB; folders of older versions go (`fc-app/src/cache_limits.rs`)
- [ ] Decide: on battery, checking proxies reads the first and last group of pictures of both files (~80 MB for 9 clips). MOV sample tables could give the times without reading media
- [ ] Faster thumbnail decode: reduced resolution or keyframes only (36 ms of 41 ms per thumbnail is decode)

**Editing**
- [x] Multitrack timeline: append, insert, overwrite, split, trim, ripple, roll, slip, delete, move; linked sound; lock, mute, solo; undo and redo
- [x] Commands choose the tracks by what a clip has and what is locked; music without a picture, timeline rate from the first shot (also after a title or music: `titles_and_sound_leave_the_rate_free`) or as chosen, which the project remembers
- [x] Transitions: cross-dissolve, dip to black and white, chips, durations, handle limits, removed ones are reported, also on opening a project
- [x] Titles (`fc-titles`): Inter, lower thirds, place and date, safe areas, fades, right-to-left text, fallback fonts for Arabic and Tifinagh
- [x] Opacity, gain and fades; fade handles and badges on clips
- [x] Compositing and timeline audio, the same in playback and export (`preview_and_export_show_the_same_pictures`, `a_whole_film_exports_exactly_as_edited_and_twice_the_same`)
- [x] Deliver: range, destination, checks, progress, cancel, retry, queue on battery, Show in Folder
- [x] Copy, cut, paste, paste and move later clips, duplicate (`fc-timeline/src/edit/paste.rs`, `fc-app/src/clip_copy.rs`)
- [x] Edits of thousands of clips are made in one pass, the same as one by one (`fc-timeline/src/edit/batch.rs`)
- [x] Media dragged onto the timeline, over a track or a new one; several selected clips dragged together (`fc-app/src/ui/timeline/media_drag.rs`, `move_drag.rs`; every way a drag ends was tried at random in the app, not in a test that stays)
- [x] The sound of a placed picture cuts only into the sound of shots on the picture's own track, never into music or the sound of other tracks' shots, by drop, F9 and F10 (`other_sound_stays_as_it_is`)
- [ ] A shot and a song dropped together over existing shots share one audio track: when that isn't A1, the sound of the replaced shot plays on under the new one
- [ ] No command moves a clip to another track, picks the track media goes to, or places only a clip's sound: these need the mouse
- [ ] Clips dragged along the timeline don't scroll it at its edges (the wheel does, while they are held)
- [ ] Markers
- [x] Nearest keyframe while dragging fast over files too slow for every picture, the exact one on a pause or release ([scrubbing.md](docs/design/scrubbing.md), section 4). Letting go of the playhead over 4K originals decoded in software still takes 0.2–0.4 s for groups of up to a second, over a second for longer ones; camera proxies about 23 ms
- [ ] Slipping clips with long groups of pictures is slow: both pictures of the pair share one decoder (`fc-playback/src/plan/cursors.rs`)
- [ ] Arabic-ending lines in tracked styles can wrap one tracking width late (the title shrinks slightly instead)
- [ ] More fallback scripts: Hebrew, CJK (large: load on demand), emoji; a heavier Arabic weight to match Inter semibold

## App and UI

- [x] GPUI shell with Resolve-style pages (Media, Edit, Color, Deliver), command palette, shortcuts, tooltips
- [x] Status bar: power profile, preview quality, decode path, frames still dropped at reduced quality
- [x] Tooltips stay beside the video, which is a window of its own (`tooltip_place.rs`)
- [x] Recovery bar for autosaved copies; crash notice
- [x] Alerts when video or sound stops working, with Try again
- [x] Tab, arrows and Enter reach panels, lists, sliders and fields; visible focus; names for screen readers (no real screen reader tried)
- [x] No video drawn while minimized or covered; an idle window asks for no redraw (read in the code, not tested)
- [x] Toolbox, safe-area guides, two pictures side by side for roll and slip, resizable track headers, coordinates for place titles, the reason for decoding on the CPU ([editing-ui.md](docs/design/editing-ui.md), section 9)
- [x] The viewer's picture has the film's shape, so titles sit and break as exported (`titles_are_laid_out_as_in_an_export`)
- [x] Films of thousands of clips draw without slowing down when everything is selected; crowded transitions are ticks (`crowded_ticks_are_left_out`). Zooming a ten-hour film can still take longer than a frame on a busy machine
- [ ] The side panel's choice between media and Toolbox isn't remembered; 👤 the held tool's name is probably hidden while over the video
- [ ] GPUI wakes every vblank while idle (~1–2% of a core): patch or raise upstream
- [x] A drive too slow for the sound is named in an alert, and Pause stops at once
- [ ] Startup sometimes takes 5–16 s in the AMD driver while the graphics card is busy

## Milestone 4 — Expand after profiling

- [ ] Position, scale, rotation and keyframes; a clip's speed in the app, speed ramps; J/L faster than 1× and reverse playback
- [ ] Color wheels, curves, RGB parade, vectorscope, waveform scope
- [ ] Adjustment layers; nested sequences
- [ ] More input profiles: S-Log3, V-Log, D-Log (JSON files)
- [ ] Sequence canvas: resolution and orientation (portrait projects)
- [ ] Proxy generation for footage without camera proxies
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
- [ ] Joules per export (the bench has them per playback minute)
- [ ] 👤 Three runs per configuration plus a 10-minute sustained run; acceptance: 4K HEVC 24 fps export >1×, warm seek <80 ms p95, grade response <33 ms p95, A/V drift < 1 frame

## Release

- [ ] 👤 Release checks from [PLAN.md](PLAN.md#release-checks) against the package on a clean machine
- [ ] Own minimal LGPL FFmpeg build; ship its notices and source
- [ ] 👤 Choose the project license
