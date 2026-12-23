# Compositing in playback and export

Playback and export share `fc-playback::plan` and the backend's `Renderer::draw_plan`. Export already depends on playback. Add `fc-titles` to playback. Keep saved edits and provider contracts unchanged for RGBA16.

`Sequence::at` treats joins as cuts and omits generators (`fc-timeline/src/query.rs:55–83`). Replace its first-layer queries in `fc-playback/src/engine.rs` (`same_picture`, `produce`, `prewarm`) and `fc-export/src/run.rs` (`preflight`, `render_all`). Proposed APIs follow. Line numbers refer to the December 17 checkout.

## Frame plan

Compile a `Program` off the UI and present threads per structural revision. Index clips and transition spans, intern assets and parse changed operations once. A worker-local `Evaluator<'seq>` borrows the immutable sequence and reuses `Vec<VideoLayer<'seq>>` for that snapshot. Only owned values or IDs cross threads.

On the playback decode thread or export render thread, `evaluate_into(index, &mut slot)` fills a queue slot at `rate.time_of_frame(index)`. Seal it after decode. Immediately before submission, `bind(&slot, &looks, &titles, target)` returns an immutable view with the newest compatible appearance snapshot. Binding only indexes prepared data.

```rust
// fc-playback/src/plan.rs, simplified. Indices address the owning slot or program.
struct Slot { program: ProgramId, epoch: u64, index: i64, time: Time,
              layers: Vec<Layer>, pictures: Vec<Picture> }
struct Layer { track: TrackId, blend: Blend, opaque: bool, a: Side, b: Option<Side>, mix: Mix }
struct Side { clip: ClipId, source_time: Time, speed: Rational, opacity: f32, input: Input }
enum Input {
    File { media: MediaId, run: RunId, wanted_pts: Time, picture: PicIx, look: LookIx },
    Title(TitleId), Solid([f32; 3]), Inactive,
}
enum Mix {
    Single,
    Join { id: TransitionId, progress: Rational, turn: Rational,
           weights: [f32; 2], dip_rgb: Option<[f32; 3]> },
}
struct Picture { key: PictureKey, actual_pts: Time, frame: FrameLease,
                 rotation: u16, pixel_aspect: (u32, u32) }
struct Appearance { rev: u64, color: ColorSetup, grade: GradeSettings, lut_id: Option<LutId> }
struct FramePlan<'a> {
    slot: &'a Slot, looks: &'a [Appearance], titles: &'a TitleBindings, target: Target,
}
```

1. Call `Sequence::composite_into` (`fc-timeline/src/composite.rs:201`). Keep top-first order. Both sides of a transition form **one layer**. Copy `ClipLayer.source_time` including handles and `opacity` including fades. Copy `TransitionLayer::weights()` and `kind.dip_color()` directly. The timeline snaps `turn` to a frame start (`transition.rs:226–248`).
2. Before resolving, mark zero-weight or zero-opacity sides inactive. Preserve weights for the dip color. Skip a group only if neither side nor the color contributes. Stop at `VideoLayer.opaque`, pure dip color, or when every side of positive weight is full-opacity media or solid. Query sound independently.
3. Resolve distinct active file requests via `preview` or `original`. Set `wanted_pts = ResolvedSource.start + source_time` once. `fc-app/src/resolver.rs::sources_of` already maps the proxy origin. Select the last PTS ≤ request, bracketed by the next PTS, with `Cursor::frame_at`'s existing boundary rules. Generators never resolve `NO_MEDIA`.
4. Use only `Blend::Over`. `GradeSettings` carries LUT, input mode and strength. `Target` carries physical size, encoding, dither depth, matte, device and surface generation. Export freezes all inputs for the job.

### Identity and edits

| What can be reused | Equality and invalidation |
|---|---|
| Decoded picture | Intern file generation, stream, proxy choice, time mapping and device/decode generation as `SourceId`. Match requests by source and PTS bracket. Key results by source, actual PTS and a serial for duplicate PTS. Invalidate affected sources on relink or uncertain resolver replacement. |
| Composition | Compare ordered active picture keys, fits, title image IDs and placement, solid/dip colors, effective opacities, weights and blend. Use canonical finite float bits. Exclude timeline index, requested times and diagnostic IDs. |
| Appearance | Use stable per-clip look slots and interned value revisions for profile, grade, bypass, LUT content, mode and strength. Compare only active revisions. A drag on another clip costs no redraw. |

Separate transport `run` and cancellation `epoch` from pixel identity. Reject stale work including opener replies on seek, rate change or program switch. Timing, visibility, opacity, transition or generator edits advance the structural revision. Re-evaluate the bounded queue and still outside the state lock. Match held pictures, rebind look slots even across splits, then publish replacement slots under a generation check. Keep the valid prefix. Resume decoding at the first missing request or the clock if late.

**Grade edits** coalesce `(program, ClipId, override)` in a latest-value mailbox. Publish an immutable look table, sampled once per draw for both sides. Resolve new LUTs off-thread and discard superseded results. Clear overrides atomically on commit, cancel or bypass. Replace `fc-app/src/grading.rs::preview_grade` and the `platform.rs` regrade worker with this engine path. Apply at the next due frame or wake once for a paused redraw. Leave epoch, decoded queue and audio intact.

**Zero steady-state allocations.** Preallocate queue, producer, retained still and in-flight slots with room for one group and two picture references per video track. Return slots on completion, drop, cancellation and error. Pre-size query, pass, trace and lookahead buffers. Move decoded frames into pooled reference-counted cells. Share leases for repeated PTS and reuse cells only under exclusive ownership. `Cursor::advance` currently clones `VideoFrame`, including an owned format string. Cache paths, trace names and parsed grades. Count allocations across warmed planning, scheduling, binding, submission and mixing with prebuilt fake inputs. Report provider costs separately (`fc-ffmpeg/src/video.rs:391–450` allocates frame wrappers).

## Scheduling pictures

Assign a `RunId` to each continuous source-time mapping, initially one per clip including handles. Merge adjacent split pieces only at matching speed and contiguous source time without overlapping demand. Two overlapping parts of one file at 2 s and 17 s need two sessions. Share identical frame requests without merging subsequent cursor positions. Key active, prepared, failed and retired entries by run and source generation, pending requests by program, epoch and run. Replace path-only checks in `Cursors::get`, `Prepared.active` and `fc-export/src/cursor.rs:107–139`.

* Reserve all live runs before choosing idle decoders. Advance each cursor independently. Keep the incoming cursor through the cut. Release outgoing lookahead at last use. Only switch idle sessions via `VideoSession::switch_source` after checking stream, device and budgets. Prepare fresh frames in one batch and publish complete slots only. Retry a failed run once per epoch, then report clip, time and error.
* Seed a rolling horizon on start or seek. Scan only newly entering frame starts up to `EngineConfig.prewarm` (1.5 s). Cache the evaluator's unresolved visible requests for production. A single future probe misses short clips. In deadline order send each run's **source time at first nonzero contribution** to the opener, including pre-cut handles. It resolves, switches or opens, seeks, primes current/next and signals readiness. Cancel stale work between pulls. Never wait for I/O holding engine, viewer or device locks.
* Replace the independent `MAX_CURSORS` and `MAX_PREPARED` limits with one ledger covering active, opening, ready and idle sessions. Proposed `fc_power::composition_limits(profile)` allows four sessions and 48 extra held surfaces, reduced to two and 32 under pressure. These are unmeasured starting ceilings. Measure decoder-internal pools, uploads and render targets separately from `frame_cache_bytes` (history and thumbnails).
* Target `Q = ceil(ahead × rate)` using rational time (default 300 ms). Set `DecodePreferences.frames_held` per run to `Q + 2 + 1 + F` for queue including producer, cursor pair, retained picture and `F` GPU submissions (initially two). Two runs at 60 fps reserve 46 extras. Size Q against peak overlap before opening. Charge fixed pools until closed. Evict idle sessions, defer speculative opens, then lower Q to a minimum of three and update `RiskMonitor` capacity. If demand still exceeds limits, report overload and offer a cached range or lighter proxy. Never evict a live side.

Honor `PowerProfile.preview` and `decoder_threads` on open. Share CPU capacity between concurrent decodes. Battery favors verified proxies. AC only raises ceilings. On pressure trim idle reservations first. Follow `health.rs` to suspend background jobs and step down preview resolution on sustained trouble. Use a lighter verified source for a decode bottleneck. Preserve cadence, audio clock and delivery quality.

## Titles and presentation

Parse `Generator::TITLE` with `TitleSpec::from_value`. Intern `(appearance_key(), width, height, PixelFormat::Rgba16, font generation)`. A bounded worker deduplicates lookahead requests, calls `TitleCache::get` and uploads one immutable texture per resident key and device. Expose the cropped `TitleImage` as a rectangle and borrowed u16 slice. Skip empty images and sample transparent black outside the crop. Keep key serialization, shaping and cache locks off presentation (`fc-titles/src/cache.rs:60–75`). Pin visible and queued assets, evict unused entries by bytes.

Multiply `ClipLayer.opacity` by `TitleSpec::opacity_at(elapsed, duration)` once. Proposed rule for handles where `opacity_at` would return zero (`spec.rs:148–173`) — extend clip-local timing by the handles and disable the spec fade on each transition edge. This preserves the opposite fade's timing. Moves and fades reuse the texture. Solids use `Generator::solid_rgb()` directly.

Add `VideoSink::show_plan(&FramePlan)`, `prepare_batch`, `prepare_assets` and a target description. The engine retains the last complete slot for redraw, replacing `Viewer::render_last` for plans. Bounds, quality, visibility or device changes publish a target generation and wake the engine outside the viewer lock. Prepare size-dependent assets and redraw once. Keep the old image until complete, counting missed deadlines. Forward all hooks through `fc-app::playback::StatusSink`. Report mixed sources and generator-only pictures as visible.

Compare composition, active appearances and target to the last successful presentation. On equality skip upload, shading and Present, including 24 fps pictures held at 60 fps. Consume the due slot and update position and health. Add defaulted `reused`, layer count and active run count fields to `TraceEvent` in `trace.rs`. Count submissions separately. Measure hitches against due intervals and train render lead only on actual draws. Invalidate reuse on failure or hide. Route visibility to `Engine::set_video_visible`. Suspend video work while hidden, let audio continue and resume at the clock. Wait on notifications while paused.

## Pixel contract and GPU passes

Factor `fc-render/shaders/grade.wgsl:174–237` steps 1–5 into a parameterized source function returning **display-encoded Rec.709**. Each file gets independent planes, `ShaderParams`, profile, grade and 3D LUT. For compositing use `build_params` with `Rec709` and dither `None`. Preserve neutral and log/display LUT order. Generators bypass grading.

Until sequences store canvas size, use the target dimensions. Every export is 16:9, and the app gives the viewer's surface exactly that shape (`picture_rect` in `fc-app/src/viewer.rs`), so titles are laid out alike in both. Apply `fit_rect` and `UvTransform` per file, including visible origin, plane padding, pixel aspect, rotation and chroma siting. Files include opaque matte outside the fit, consistent with timeline coverage. Use black for export and offscreen, the inverse monitor transform of the viewer's `BACKGROUND` for preview. Place titles across the canvas. Compare at matching size, matte, sources and encoding.

Multiply **all four channels** of premultiplied A and B by their effective opacity. Files and solids start with alpha one. Titles are already premultiplied. An inactive side is zero.

```text
single     L = A
dissolve   L = wa*A + wb*B
dip        L = wa*A + wb*B + clamp(1-wa-wb, 0, 1)*(dip_rgb, 1)
over       D = L + (1-L.a)*D
```

Walk groups bottom to top over opaque black. Separate over operations for a dissolve would attenuate A twice. Finish once. Delivery keeps Rec.709 unchanged. `Rec709OnSrgbDisplay` applies gamma-2.4 display simulation and the sRGB curve, then the existing position-based 8-bit viewer dither. Disable sRGB texture conversion. Preserve `Linear` and `Srgb` direct modes and reject unsupported composite modes.

| Shape after pruning | Submission |
|---|---|
| Empty | Show the existing gap or export opaque black in order. A pure dip color is a solid, never a gap. |
| One file at unit weight and opacity | Use `Renderer::draw` with today's `RenderLook` directly into the swap-chain, offscreen or export target. One draw, no extra texture, copy or flush. |
| Any other single group | One fullscreen fragment shader samples up to two independently fitted inputs, computes L over black and finishes directly. A dip samples one side plus constant color, or just color at the turn. |
| Multiple groups | Clear one pooled `R16G16B16A16_FLOAT` target to opaque black. Draw once per group in one accumulation pass. Blend L with ADD, ONE, INV_SRC_ALPHA for RGB and alpha. Scissor single titles to their crop. Unbind before sampling the accumulator in one fullscreen finish draw. |

**Portable work.** Put uniforms, pass selection and CPU math in `fc-render`. Mirror group math, geometry, title sampling and finish with `cpu::shade`, testing noise separately. Append `composite.wgsl` to the grade source for new entries. Keep group 0 bindings 0–5 for A and the shared sampler. Use 6–10 for B's parameters, planes and LUT, 11 for mix/rect constants, 12–13 for titles and 14 for the accumulator. Use canvas vertices, explicit LOD 0 in conditional sampling and dummy views for unused inputs. Check uniform offsets.

**D3D11.** Translate all entries in `fc-gpu-d3d11/build.rs` with the sampler rewrite and MSL/SPIR-V checks. Share `Renderer::draw_plan` across Viewer, OffscreenSink and export. Validate API, device and slice on zero-copy import or request CPU fallback. Pool by device, usage, format and dimensions with one accumulator per in-flight slot. Reserve separate upload planes per concurrent software input and submission. Cache decoder views per live pool and slice. Use RGBA16 UNORM title crops. Replace `renderer.rs::lut_view` (335–359) with a byte-bounded RGBA32F LRU keyed by device and immutable LUT content ID. Pin the active set including both dissolve LUTs. Strength only changes uniforms.

Prepare views, LUTs, states and constants outside `D3d11Device::lock_context`. Lock for uploads, bind/draw/unbind and copies. Unbind every SRV and target, restore blend state, release before Present or waits. Hold leases until a GPU completion event or export staging-map completion. Never poll. Retire closed decoder views promptly because they retain the entire texture array (`renderer.rs:243–249`). On resize or device loss retire the generation and wake waiters.

## Export

1. Before `reserve_temp`, writer creation or rendering, walk the range from `ExportJob::frames()` through the same evaluator with reusable validation scratch and no decode. Check both sides of reached joins, including handles, before pruning. Walk `audio_parts_into` over the snapped range and check intersecting transitions on audible tracks via `Track::transition_span`. Deduplicate by clip and asset. Resolve required originals once, check streams and renderer capabilities, and retain results. Protect all project files from overwrite regardless of visibility.
2. Allow v1 `framecut.grade` on media video, `video.opacity` on video and `audio.gain` on audio. Validate solid and title versions, templates, parameters and join kinds. Reject malformed or duplicate operations, unknown kinds/versions, `TransitionKind::Other`, missing originals and missing or invalid LUTs. `GradeParams::from_operations` and `LutCache::settings` (`grade.rs:59–107`) tolerate failures. Use a strict `Result` loader, require `CubeLut::ThreeD` and a known input mode, and pin contents. Report clip, operation/version, time and path. Only preview may warn and use the model's fallback.
3. Add `FrameRenderer::begin_plan(&FramePlan)` in `fc-export/src/render.rs`. `D3d11FrameRenderer` calls a public `Renderer::begin_plan_rgba16` that owns readback slots, invokes `draw_plan` and retains required leases. Replace `Sources::new(2)` in `render_all` with run reservations. Share `ExportThreads.decode` across active cursors. Reserve cursor pair plus `depth()` per run, serialize or reduce depth under pressure and refuse impossible jobs at preflight. Sample at `time_of_frame(first+i)`, emit at `time_of_frame(i)` including repeats and black gaps. Preserve FIFO `finish`, default depth two, backpressure, cancellation drain, probe validation and publish-after-success.
4. Today's target is full-range Rec.709 RGBA16 UNORM without dither, followed by `finish_rgba16` and `MediaWriter::write_video(Rgba16Picture)`. For P010 feed a sampleable direct/pair target or the finished accumulator to the parallel conversion pass. Only the converter applies matrix, limited range, chroma filtering/siting and 10-bit quantization. Bypass CPU gain. The converter's bindings are still unsettled.

Negotiate once per job when adding writer formats. Change `finish`, `finish_one`, `Msg::Video` and buffer return together for RGBA16, pitched P010 planes or a same-device encoder-pool lease. Synchronize readiness and recycle only on encoder release. Fall back to readback for the same preset. Keep native handles out of the plan.

## Audio

Built (wave 3b) in `fc-playback/src/mixdown.rs` and its modules, on `fc-audio`'s kernel. `Program::compile` turns `Sequence::audio_parts` over the whole timeline into parts indexed by track, once per audio revision. Parts keep their full half-open extent including transition handles. `Program::sounds_like` compares source identity, mapped times, speed and envelopes over the queued range, so an edit swaps queued sound only when it changes it. Covered video still contributes sound. `SourceResolver::audio` finds a clip's sound apart from its picture: audio-only files, and the original's sound where the proxy has none.

**Placement and resampling.** Output frame n of a block is `t = base + n / rate`, heard where `start <= t < end` (both bounds rounded up), and reads `src.start + part.source.start + (t - part.timeline.start) * part.speed`. Sources are decoded at their own rate onto their own sample grid from block timestamps, so stream offsets and holes stay. At 1× with equal rates samples are copied from the nearest one (at most half a sample, about 10 µs, off). Everything else goes through one windowed sinc with an exact rational phase (`SourceMap`, `Sinc`: 64 taps, 512 interpolated phases, Kaiser window, cutoff scaled by `min(1, 1/ratio)` with the taps growing to match), pitch following speed. No sample depends on block boundaries or on what was mixed before. Parts over 64 source samples per output sample are silent.

Each part is multiplied by its envelope per sample, summed in f32 in track order, and the non-finite check and soft limiter run once. The timeline supplies gain, quarter-sine fades, equal-power crossfades and silence at the dip turn (`composite.rs`). The bus is stereo: mono plays at its own level on both sides, more channels are mixed down by the decoder, and other output shapes are mapped at the end.

**Threads.** `TimelineAudio::prepare` opens, seeks and decodes, and may block; `mix` only computes: no lock, allocation or decoder call. In playback the feeder thread, which isn't real-time, runs both about a quarter second ahead of the device, so there is no separate mixing thread to hand buffers to. A second thread opens decoders two seconds ahead of their clips; seeks and pauses discard its requests by round. Export runs the same steps synchronously and fails on any decode error, naming the file. The device callback owns its state and only copies from the ring (wave 1c).

**Clock handoff.** When an edit gives a silent timeline its first sound, the feeder starts the device on silence beside the running monotonic clock, waits until the device's clock moves, shifts it onto the time shown and only then hands over. Removing the last sound hands back. Lost, stalled and repeatedly failing devices are reopened, then given up to the monotonic clock until the next start (no audio system reports a new device to a program without an open stream, and we don't poll). Sound that isn't ready stops video for at most a second (five at a start or seek): then the monotonic clock carries on, and the device joins it again the same way once the file has been read (`ClockLink::now`, `went_on`).

## Acceptance

* **Timeline.** Mirror `fc-timeline/tests/compositing.rs` in planner tests. At 24, 60 and 24000/1001 fps, match IDs, source times, progress, turn and weight bits against `composite_at_frame` before, throughout and after each alignment. For a four-frame join starting on grid, offsets 0, 2 and 3 give dissolve weights (1,0), (½,½), (¼,¾) and dip weights (1,0), (0,0), (0,½). Offset 4 is incoming only. A three-frame dip starting at the cut turns at 1/3. A one-frame dip is pure color. Include a half-frame start, variable PTS and a nonzero stream origin.
* **Pixels.** Test two LUTs, mixed layouts, rotated anamorphic footage, partial alpha, stacked transitions, both dips and title edges. Without dither require maximum absolute RGB error ≤ 2/1023 on flat patches versus CPU. On sampled footage keep `gpu_render.rs` limits of median ≤ 1/255 and p99 ≤ 5/255 with a LUT (4/255 neutral). Test monitor conversion after blending, noise amplitude and identical direct-path bytes separately.
* **Export.** Extend `fc-export/tests/export.rs` with a same-file dissolve, dip, lower third across a cut, gap and linked audio. Start a subrange inside a handle. Probe count, preset, color, orientation, audio and duration with `validate.rs`. Compare pre-encode samples to CPU. Separately decode boundary frames and title fades by output PTS. Require worst mean RGB tile error < 0.01 versus original-quality Rec.709, including title tiles. Check audio cues within one frame.
* **Bench.** Add `dissolves` and `dissolve-cuts` in `fc-bench/src/script.rs`. Repeat three-second shots C076 at 1 s, C076 at 13 s, C075 at 1 s and C057 at 2 s to 90 s. Apply centered half-second dissolves at the first two joins per cycle, a dip at the third, and a title across one join. Control keeps identical in-points, grades and title, with hard cuts.

```sh
scripts/heavy.sh --exclusive cargo run --release -p fc-bench -- --headless --script dissolves --fps 24 --seconds 90 --profile battery
```

Run both scripts and existing `cuts` at 24 and 60 fps in both profiles. Record three warm runs per condition and a ten-minute sustained run. After preroll require zero drops, skips, underflows and errors, no additional hitches or quality reductions versus control, and no baseline regression. Require warm grade response < 33 ms p95. Headless disables audio (`fc-bench/src/run.rs:216`). Test zero underruns and < 1 frame drift on fake output. Actual display and audio checks require owner permission and `scripts/screen.sh`.

**Proposed energy gate** — median net joules per playback minute ≤ 110% of matched control and ≤ 110% of the previous comparable dissolve baseline when available. Use `fc_platform::energy_meter()` and `EnergyMeter::used` on the same named package rail. Subtract idle watts × elapsed seconds before normalizing. Match adapter, size, profile, actual power source and headless mode in `main.rs::incomparable`. Enforce the budget in `regressions`. Missing counters or nonpositive net control leave energy unverified. Forcing a battery profile on AC cannot measure battery drain.

## Merge order and ownership

Rows in a wave can run in parallel. Merge each wave before starting the next. Keep existing callers working until the listed switch. Serialize any `Cargo.lock` updates.

| Wave | Crates touched | Change and tests |
|---|---|---|
| 1a | `fc-render` | Extract grade/finish without changing existing entry points. Add group equations, shaders, pass descriptors and CPU mirror. Test layout, endpoints, translucent over and direct parity. Coordinate shader boundaries with the P010 owner. |
| 1b | `fc-power` | Add composition ceilings as a pure helper. Test overrides, pressure and both profiles. |
| 1c | `fc-audio` | Expose final limiting, a slice-based mix kernel and reusable slot rings (dropped again in 3b: nothing needed them). Remove callback lock. Test limiting once, replacement, flush races, paused seeks and recovery on the fake device. |
| 1d | `fc-bench` | Add paired fixtures and energy comparisons. Test exact handle availability, same-file joins, mismatched rails and regression exit status. |
| 2 | `fc-playback` | Add program, evaluator, pooled cursors, run reservations and title preparation. Test timeline parity, covered skips, two same-file cursors with no repeated seeks, handle prewarm, allocation counts and stale replies. Keep existing sink calls live. |
| 3a | `fc-gpu-d3d11` | Translate new entries and implement `draw_plan` and `begin_plan_rgba16`. Test pixels, two software uploads, two resident LUTs, one title upload per size, no direct intermediate and release on cancellation. |
| 3b (done) | `fc-playback` | Wire `TimelineAudio`, feeder and clock to prepared parts. Test one block versus irregular chunks, same-file crossfade, squared normalized gains summing to one, silence at turn, 800/48000 offset, 2/5× and 2×, limiter, tail and zero mix allocations. |
| 4a | `fc-playback`, `fc-gpu-d3d11`, `fc-app` | Switch queue, presentation, live grades and `VideoSink` together. Update Viewer, OffscreenSink, StatusSink, CountingSink and engine test Sink. Test 24→60 holds, grade drag with a full queue and no decode, seek, resize, hide/show, step-down, surface pressure and old trace loading. |
| 4b | `fc-export` | Switch preflight, cursors, `FrameRenderer`, D3d11FrameRenderer and both NoRenderer fakes in `tests/export.rs` and `tests/publish.rs`. Test unsupported operations, missing LUT on the incoming side and offline lower layers before any begin/temp creation. Test FIFO, cancellation and the export fixture. |
| 5 | `fc-bench` | Check logical ticks versus submissions and layer counts. Run the performance matrix and verify a deliberately failed run preserves its baseline. |
| Later | `fc-media`, `fc-ffmpeg`, `fc-render`, `fc-gpu-d3d11`, `fc-export` | Integrate the separately developed P010 pass and negotiated writer inputs, including FfmpegWriter and all renderer fakes. Test plane pitch, range, chroma, CPU parity, fallback, lease retirement and cancellation before enabling native surfaces. |

Run each affected crate's tests and clippy through `scripts/heavy.sh`, plus workspace tests and both portability checks before integration. Run exclusive cuts benches for playback or power changes. Keep the timeline and title APIs unchanged.
