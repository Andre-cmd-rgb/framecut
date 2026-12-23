# Framecut architecture

**Design decisions, as built.** What is planned and not built says so.  
Build one native app in Rust, Windows first, with nothing in the engine that ties it to Windows. Give the timeline a simple job. At a given time, describe which source ranges, layers, effects and audio should be present. Let replaceable media modules decide how to get those frames and samples onto whatever machine Framecut runs on. Let one power policy decide how much work is worth doing.

The practical test has four parts. A film mixes today's iPhone HEVC footage with a future camera's ProRes clips and keeps every edit after a decoder change. It exports in a newly added format. It runs on a desktop with an NVIDIA GPU without any code that assumes a laptop. And a macOS or Linux port means adding platform adapters, not editing the timeline, color math or saved projects.

Framecut is standalone. It does not depend on crates, binaries or tools from any other app.

## Why Rust

GPUI is Zed's own UI framework. It suits the fast, minimal interface we want and already runs on Windows, macOS and Linux. Rust ownership helps express when a decoder can safely reuse a frame while the GPU and UI work asynchronously, and the core crates compile on every platform without changes. Native API bindings still need careful lifetime and synchronization tests.

| Choice | Where it fits | Cost to weigh |
|---|---|---|
| Rust with one WGSL shader, translated by naga at build time, and a thin native GPU backend per platform (Direct3D 11 on Windows) | Editor, scheduling, media integration and GPU grading | Native media libraries need bindings, and each platform needs a backend that imports decoder surfaces and presents. Keep the low-level calls in a few modules. |
| C or C++ | A vendor codec SDK, a mature library or a measured bottleneck | A full rewrite would repeat the GPU and UI integration work. Use a small native adapter first. |
| C# | An alternative Windows UI if a prototype proves substantially faster to build | A second runtime and another boundary around GPU surfaces and callbacks. Start with the existing GPUI path. |

No language comparison has been benchmarked here. Compare alternatives on the same footage, rendering quality, hardware path and power profile. Measure frame deadlines, copies and watt-hours. Revisit the language of a specific module if profiling or an SDK requirement warrants it.

## FFmpeg integration and packaging

**Use dynamic linking for the first release.** On Windows, ship one package containing `Framecut.exe` and matching, versioned FFmpeg DLLs beside it. Other platforms ship the same libraries in their native form (dylibs in the app bundle, shared objects beside the binary). Rust calls their C APIs in the Framecut process. The application must never launch `ffmpeg.exe` or `ffprobe.exe` for import, thumbnails, playback, proxies or export. Earlier command-line benchmarks are reference measurements only. Developers may still use the bundled command-line tools to inspect test media.

- **Now:** a pinned prebuilt LGPL shared build, named in `third_party/ffmpeg.pin`, fetched by `scripts/fetch-ffmpeg.ps1` (Linux: `.sh`) and checked against its SHA-256. See [third_party/README.md](third_party/README.md).
- **Before a public release:** build from a pinned FFmpeg revision under the LGPL. Disable command-line programs, networking and unused components. Enable the file readers, writers, parsers, codecs and dependencies required by tested workflows. Leave out GPL-only components such as x264 and x265 so that licensing options stay open. Record the build configuration, supported formats and redistribution notices with each release.
- Enable D3D11VA hardware decoding and the hardware encoders for AMD (AMF), NVIDIA (NVENC) and Intel (Quick Sync). They are compatible with an LGPL build. Whether each one is offered at run time depends on probing, not on the build.
- Start with `libavformat` for probing and container I/O, `libavcodec` for selected codecs, `libavutil` for shared types and utilities, and `libswresample` for audio conversion as needed. Keep native calls and resource ownership inside the FFmpeg adapter. Keep timeline scheduling and grading in Framecut.
- Use FFmpeg's D3D11VA or D3D12VA decoding as the first hardware path. It returns GPU textures on any vendor's GPU and does not rely on the Microsoft Store HEVC extension that Media Foundation needs. A Media Foundation provider can be added later if measurements favor it. On macOS the same role goes to VideoToolbox, and on Linux to VAAPI or Vulkan Video. Use software decoding for streams the GPU cannot decode, such as HEVC 4:2:2 on the 780M.
- Ship and test the DLLs and Rust bindings as one compatible set. Resolve libraries from the app installation. Report missing or mismatched components with a repair action. Avoid relying on system FFmpeg installations.

Revisit static linking only if single-file distribution becomes a priority. Review licensing and update procedures for the exact build before distribution. Keep the provider interface independent of that choice.

## Module boundaries

Start with one crate per module in a Cargo workspace, compiled into one executable. Keep the source of each platform-specific dependency obvious.

| Module | Owns | Contract with the rest of the app |
|---|---|---|
| Project and timeline | Source IDs, tracks, rational time, edits, undo and versioned saves | Given a timeline time, return source times, visible layers and audible ranges. Runs in tests without GPUI, codecs or a GPU. |
| Media catalog | File identification, stream metadata, indexes, proxy pairing, proxy generation and relinking | Return source descriptions and verified mappings between original and proxy times. (Generating proxies is planned, not built.) File extensions are discovery hints. |
| Media providers | Container readers, video and audio decoders, encoders and container writers | Advertise capabilities, open a session and return timestamped frames, samples or encoded packets. Keep library-specific objects private. |
| Power policy | Power source, Windows power mode, battery saver, thermal and memory pressure, user override | Publish the current profile and its budgets. Notify subscribers when it changes. |
| Playback and audio | Audio clock, mixing, scheduling, seek cancellation and caches | Request only the layers and audio needed for the current time. Choose among verified sources and providers within the current profile's budgets. |
| Color and composition | Input profiles, working space, LUTs, effects, transitions, titles and blending | Consume described frames and a render plan. Share the operation order between preview and export. Keep a CPU reference for every operation. |
| Export | Presets, original-quality render jobs, encoding, muxing, validation and the export queue | Render an immutable snapshot of the edit, independent of the live playhead. Publish the file after validation. |
| Platform adapters | Everything that differs per OS: power-source readers, hardware decode surfaces and their GPU import, window presentation and packaging | Implement engine interfaces. Only these crates use `cfg(target_os)` or call OS APIs. |
| Desktop app | GPUI panels, input, command palette, window presentation and startup wiring | Register available providers, profiles and platform adapters once, issue editing commands and display status. Present the engine's frame without reading its pixels back to the CPU. |

The timeline defines edit data. The engine defines the interfaces it needs. FFmpeg and platform adapters (Windows first) implement those interfaces. Only startup needs the complete list of implementations. Keep concrete API handles, vendor names, OS names and codec-specific decisions out of the timeline and panels.

### What crosses a boundary

- **Source description.** Stable media and stream IDs, container, codec, profile, coded and display sizes, orientation, time base, presentation timestamps, pixel layout, bit depth, chroma, alpha and color metadata. Preserve unknown values and record user overrides separately.
- **Video frame.** Source identity, presentation time, duration, visible rectangle, actual color and pixel layout, plus a shared reference to a GPU surface or CPU planes with strides. Hold the resource until its last consumer finishes. Use GPU synchronization before surface reuse. Release scarce decoder surfaces promptly, using a GPU-local copy into a bounded pool when needed.
- **Audio block.** Stream identity, start time, sample rate, channel layout and sample count. Convert to the mix format at the audio boundary. Perform decoding and allocation outside the audio callback.
- **Edit and render operations.** Stable IDs and versioned parameters. Save the intended look, transform, effect order, input profile and LUT identity. Keep transient decoder names, GPU handles and proxy cache locations out of saved edits. Preserve unknown operations when reopening projects and flag any that prevent faithful export.
- **Power profile.** Profile name, preview quality ceiling, decoder thread budget, cache budgets, allowed background jobs, GPU adapter preference and export scheduling.

## Power policy

One module decides how much work is worth doing. Efficiency is the rule in every state: do only the work that's needed, finish it, then go idle. The power source changes the ceilings, not the rule. Plugged in, the same work finishes faster because the hardware runs at higher power limits, and thumbnails and waveforms are made ahead in the background.

The policy itself is plain, platform-independent code. It takes in observations from a platform reader: power source, OS power mode and battery saver, thermal and memory pressure. It also honors a user override. Every other module reads the current profile and reacts to changes; none checks the battery itself. A desktop reports AC power permanently, so no laptop logic leaks into the engine. The [plan](PLAN.md#power-profiles) lists what each profile allows.

- Apply a change at the next safe point: the next frame request, decoder session or background job. Never interrupt playback to switch.
- On machines with two GPUs, use the integrated GPU by default. Use the discrete GPU only when plugged in and a job measurably benefits from it. Switching adapters live is a later optimization.
- Keep the screen on while a film plays in a window that can be seen, and at no other time. The app asks through `fc-platform` (Windows only so far).
- Record the active profile in every playback trace, so measurements are always comparable.
- Work that runs together shares one CPU budget (`fc_power::WorkBudget`), playback first. `fc-app`'s `work_shares.rs` divides it again whenever playback, an export, an import, thumbnails or waveforms start or stop, and each takes its new share while it runs.

## Color pipeline

Decode each source through its input profile into floating-point scene light in one wide-gamut working space. Grade there, then apply the output transform. Preview and export share the same operations.

An input profile is data, not code. It holds a name, a transfer function (a built-in curve family with parameters, or a 1D table), primaries and white point, the default YUV matrix and range, and rules that match it to camera metadata. Apple Log is the first profile. S-Log3, V-Log or D-Log are new files. A profile that needs a new curve family adds one shader function, its CPU reference and reference patches.

## Compositing, transitions and titles

Layers keep the single-clip path as cheap as it was before them.

- **Timeline model.** A transition is an explicit object between two adjacent clips on one track: kind (cross-dissolve, dip to black, dip to white), duration, and alignment (centered on the cut by default). It may only use source frames that exist beyond each clip's edit point (handles); an edit that would need more is refused, as Resolve does. Generator clips (titles, solid colors) are clips whose media is a versioned generator spec instead of a file, so they edit, link, trim and undo like any clip. Each video clip gets an opacity, stored as an operation next to its grade.
- **Query.** `Sequence::composite_at(t)` (or `composite_into`, which reuses the caller's list) reports, per video track top first, the clip or the two clips of a running transition with the transition's progress. Fully opaque layers hide everything below, so the engine stops there: covered layers are never decoded.
- **Order of operations.** Each source is graded on its own (input profile, grade, look) into the display signal, as today. Layers then blend bottom to top in display space, which matches Resolve's default behavior for dissolves. Titles and other generators are drawn in display space after the grade and are never graded. One compositing pass on the GPU per output frame; with a single opaque layer it is skipped entirely and the grade writes straight to the target.
- **Playback.** A queued frame holds every layer it needs. Near a dissolve the decode thread keeps two cursors in step and prepares the incoming clip's decoder as for a cut. Titles rasterize once per output size (`fc-titles`) and upload once as a texture. Looks, grades and titles are bound to a frame right before it is drawn, so a grade being dragged reaches the next frame shown and discards nothing decoded. The engine keeps the frame on screen and draws it again when the viewer's size, a title or a grade changes; a frame that comes out the same as the one on screen (24 fps on a 60 fps timeline) isn't drawn at all.
- **Export** uses the same compositor and the same order, so preview and export match.
- **Audio** follows the picture: dissolves crossfade linked audio by default; audio gain and fades are per-clip operations mixed by `TimelineAudio`.

## Export conversion (cut from v1)

The shader, its parameters and its CPU mirror exist and are tested; nothing uses them yet. Today export reads back the finished picture as 16-bit RGBA (66 MB per 4K frame), and the writer converts it to Y′CbCr with swscale on the CPU. That conversion is to move to the GPU, so export reads back only the encoder's planes (25 MB for 4K P010) and the CPU does no color work.

- **`fc-render`** owns the portable half: the conversion shader (`shaders/convert.wgsl`, a separate module with its own two bindings), its parameters (`ConvertParams`), a CPU mirror that produces the same codes bit for bit, and the exact f64 reference. Matrix, range and depth are data, so Rec.2020 or full range need no new shader code. The shader computes in 32-bit integers, so every GPU agrees with the mirror. Chroma is filtered and sited as the CPU path's swscale settings do it: left-sited, centered between rows. The arithmetic is exact, so the CPU path's gain correction for swscale goes away.
- **The platform adapter** (`fc-gpu-d3d11`) translates the shader like the grade shader and runs its two passes on the finished target: luma into an R16 target, chroma into an RG16 target at half size, or into the planes of a P010 texture that an encoder takes directly. It then reads them back.
- **`fc-export` and the writer** accept those planes in place of RGBA16, negotiated once per job. Readback of RGBA16 and swscale remain the fallback.

## Choosing a playback path

1. Probe the actual tracks. A MOV container can carry different codecs. Treat container reading, video decoding, audio decoding, encoding and container writing as separate capabilities. One provider may handle several steps internally to avoid extra copies. See [FFmpeg's pipeline overview](https://ffmpeg.org/ffmpeg.html#Detailed-description).
2. Query providers for the exact stream profile, resolution, rate, chroma, bit depth, output layout and device. Check whether the renderer can use that output directly. Verify with a real open and first decode. Cache results by provider version, device and driver, and invalidate them when those change.
3. In both power states, prefer the lowest-energy verified path that meets the frame deadline, preserves timing and color, and reaches the profile's quality floor. Plugged in may raise that floor, for example to originals at viewer size when the GPU decodes them in hardware. On the reference laptop the default path is a matching 1080p camera proxy decoded to a GPU surface. Export always resolves the original. Never assume every HEVC stream can use the same path.
4. Choose a session at open or at a deliberate switch. Keep capability checks, file probing and provider discovery out of the per-frame loop. Pass shared frame references through bounded queues. Reuse prepared frames for paused grading.
5. On decoder failure, cancel outstanding requests, reject stale results, reopen a compatible source at the requested timestamp and resume against the audio clock. Avoid retry loops. If no path can keep up, show the limitation and offer a verified proxy or a cached range. Record any missed deadline.

Expose **can import**, **can play in real time at this rate**, and **can export** independently. A codec listed by a library only establishes a candidate. The [playback and power tests](PLAN.md) establish which combinations the app can promise.

**Viewer presentation.** Present decoded and graded frames through shared GPU textures without CPU readback. If GPUI's redraw loop cannot hold the source cadence, give the viewer its own swap chain so that UI redraws and video presentation never wait on each other. The texture sharing is per platform and lives in the platform adapter.

**When playback can't keep up.** The engine reports playback at risk when a frame is dropped, late or missing or the queue runs low, and clears it after two quiet seconds, or after longer each time (up to 32 seconds) when the trouble comes back as soon as other work resumes; the app pauses thumbnails, waveforms and proxy checks meanwhile, and an import or export goes on with the least it can. If the trouble repeats, the viewer renders smaller (two thirds, at most 720 lines) until playback has been healthy for a while, twice as long each time it has to step down again; pausing restores full quality. Frames still dropped at the smaller size are reported too, and the status bar says so. So is sound that keeps running out because its file is read too slowly: an alert names the file. Frame rate, audio clock and export never change. A decoder that falls more than three frames behind skips to the frame due next. While video can't be seen, nothing is decoded or drawn and sound plays on. Decoded pictures stay for a while, within half of the profile's `frame_cache_bytes` in memory and in the surfaces a decoder has to spare on the GPU, so going back to one decodes nothing. Edits during playback keep the queued frames and sound they don't change; a new timeline closes the decoders it no longer uses. When the graphics device is lost, the engine lets go of everything made on it and stops video, not sound, until the viewer has another one.

## Extending Framecut

Every extension registers at startup in one place. The engine asks registries for capabilities; it never names a vendor, codec or camera.

| Example request | Expected change | What should stay unchanged |
|---|---|---|
| Read ProRes 422 in MOV | Check the existing reader and decoder first. Preserve 10-bit 4:2:2, provide a compatible upload or conversion path, validate seeks and offer proxies if required. | Timeline, controls, saved edits and grade math for a supported input color space. |
| Support a camera that shoots S-Log3 | Add an input profile file with its curve, primaries and metadata match rules. Verify reference patches against the manufacturer's conversion. | Decoders, timeline, grade controls and saved projects. |
| Use NVIDIA's encoder and decoder | Register an NVENC encoder with tested presets, and check that D3D11VA already covers decoding. Probe per device and driver. | Timeline, color, other vendors' paths and the power policy. |
| Deliver AV1 in MP4 | Register an encoder and compatible writer combination, negotiate input surfaces and expose a tested preset. Validate the output independently. | Source decoding, timeline editing and preview. |
| Read an existing codec from another container | Add reader support, stream selection, metadata and time mapping tests. | Decoders that already accept the resulting stream and the rest of the editor. |
| Add a color effect | Register a versioned operation, controls, a GPU implementation, a CPU reference and reference tests. Invalidate only affected cached results. | Container handling, codecs and timeline timing. |
| Port to macOS or Linux | Add platform adapters: a power-source reader, a hardware decode path and its GPU import, presentation and packaging. Run the core test suite on the new platform. | Timeline, color math, providers' contracts, shaders and saved projects. |

Some additions are larger. RAW development, a new HDR output, alpha compositing or an unfamiliar pixel layout may need a new processing stage or renderer support. Add the smallest missing capability and keep the new assumptions local.

### Definition of done for a new provider

- [ ] Verify first and last frame, random and reverse seeks, variable timing, rotation, cancellation, audio offsets and missing streams against known samples.
- [ ] Compare color patches and frame identity across hardware, software and proxy paths. Check the original-quality render separately from compression differences.
- [ ] Force a missing decoder, unsupported profile, mid-playback failure and unavailable encoder. The project must reopen without losing edits. Explain the affected action and available alternatives.
- [ ] Repeat the battery and plugged-in tests at the rates being advertised. Report presentation misses, audio gaps, memory, CPU/GPU transfers and energy per minute. Recheck existing HEVC performance on the reference laptop.

## Testing for parallel work

Many agents will change Framecut at once, so each module must prove its own correctness.

- Every module ships contract tests that run without a window.
- Color operations keep a CPU reference and golden frames from the test media manifest.
- Playback and power changes run the bench and compare against the last saved trace. A regression in dropped frames or energy blocks the change.
- A change to a shared contract updates its tests and every implementation in the same change.

## How far to take modularity

Ship built-in providers first. That keeps installation simple and allows internal interfaces to evolve. If a third party later needs a separately distributed plug-in, define a small versioned C interface with explicit buffer ownership and capability negotiation. Keep Rust types behind it because the [native Rust ABI has no stability guarantee](https://doc.rust-lang.org/reference/items/external-blocks.html#abi). Avoid a general plug-in loader until a real integration needs one.
