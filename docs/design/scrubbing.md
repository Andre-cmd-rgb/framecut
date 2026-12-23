# Engine responsiveness: scrubbing, history and live grades

GPT-6.3 Astra, 2026-12-18 (advice; read-only review of the working tree including the engine review's fixes). Thresholds and cache shares are starting values to measure, not facts.

**Priorities: cancellation, decoded-frame reuse and live grade binding.** The engine already limits paused playback to one requested picture; the latency problem is the work inside that request, which keeps running long after the pointer moved. The 60 fps editing trace (`traces/headless-cuts-60-edits.summary.json`: 3 drops, 1 underflow, 1 hitch over 19 edits) is the concrete regression case for editing.

## 1. Explicit scrub intent

`engine.rs:1318` already sets `want = 1` when `still_pending`, zero when satisfied or hidden, and the queue depth only when playing; `prewarm()` runs only for playback; `pause()` clears queued surfaces. Keep these invariants. `cursor.rs` keeps current and next pictures because exact VFR selection needs a PTS bracket, and FFmpeg decodes through the target and keeps its successor: those reads are needed for exactness.

```rust
enum SeekIntent { Exact, Dragging, Settle }
struct SeekRequest { id: u64, time: Time, intent: SeekIntent }
```

- `Engine::seek(time)` stays exact and compatible. Add `Engine::scrub(time, intent)` using the existing state mutex and latest target (no FIFO of seeks).
- A default `Transport::scrub` forwards to `seek`; `EngineTransport` (`fc-app/src/playback.rs`) implements it, keeping per-slot routing.
- `fc-app/src/ui/timeline.rs:563` `flush_seek()` sends `Dragging` during a gesture and `Settle` on release, even when `pending_seek` is empty; the same for source scrubbing (`ui/mod.rs:513`). Pause once at drag start. Clicks, steps and keyboard jumps stay exact.
- Skip identical satisfied requests; keep explicit refreshes after visibility or resolver changes.

Tests: one still, zero speculative opens, no decoding after satisfaction, hidden window, release without a further move, play right after a drag.

## 2. Cancel stale work inside decoding

Today `decode_until_shutdown()` checks `epoch` after `produce()` returns, so a superseded request can decode a whole GOP, prepare GPU work and even start obsolete prewarming.

- `Shared.cancel_generation: AtomicU64`; one place advances it for seek, pause, restart, structural edit, clear and shutdown. A cheap token holds the expected generation; `run` stays separate for playback continuity.
- Pass the token through `produce`, `decode_frame`, `Cursor::frame_at`, `advance`, `seek`, `pull`. Check between pulls, around resolution and opening, before `sink.prepare`, publication and prewarming.
- `OpenRequest` gets a generation and unique identity: obsolete preparations and replies are rejected (keep the `releases` and `note_active` fixes), `take_prepared()` wakes on cancellation, and an old reply can't remove a newer request for the same media.
- Recheck right before submission and before reporting position; a submitted GPU draw can't be recalled, so suppress stale completion notifications.

Provider: `VideoSession` (`fc-media/src/provider.rs:101`) gets defaulted cancellable seek/read methods taking a portable `DecodeControl`, with a distinct `Cancelled` outcome (not EOF, not failure). Update mocks and contract tests together.

FFmpeg (`fc-ffmpeg/src/video.rs`): check cancellation in both `receive()` loops, between packet reads, sends and receives, through `next_frame()` preroll and backward retries, and around hardware rejection and software reopening.
- On cancel: release temporary frames and pending output; invalidate a partly advanced cursor and require a fresh seek when its position is uncertain; keep valid sequential progress so continuous dragging doesn't starve.
- Codec calls stay on the owning thread; never flush concurrently; keep seek-then-flush. Caller-held frame references survive decoder flushes.
- For blocking demux, install a stable session-owned `AVIOInterruptCB` before opening input (`fc-ffmpeg/src/lib.rs`), checking atomics only; reopen interrupted inputs when needed. It covers cooperating I/O, not codec or driver calls.
- Keep the original exact target through software fallback. Cancellation is never recorded as a hardware rejection, never uses the retry allowance, never blacklists a source. Refresh the cursor's decode-path label after fallback.

Expected: obsolete work stops within the current packet/frame operation. Tests: cancel during long preroll, non-video packet skipping, hardware fallback, pending opener waits, shutdown; exact recovery against sequential PTS.

## 3. Bounded PTS history

`fc-playback/src/plan/history.rs`, owned by the decode thread: a preallocated bounded LRU plus a per-source ordered PTS index.

```rust
struct Entry { source: SourceId, pts: Time, next_pts: Option<Time>, serial: u64, frame: FrameLease, bytes: u64 }
```

- `SourceId` includes file generation, stream, proxy choice, time mapping and device/decode generation (path alone is not enough). Use `src.start + layer.source_time` exactly once.
- Lookup: latest PTS ≤ target with a proven successor > target. Handle duplicate PTS, first-frame clamping and confirmed EOF explicitly; never infer a missing bracket from nominal fps.
- Insert pictures already decoded by cursor advancement and FFmpeg preroll through a light observer on `DecodeControl` (otherwise backward steps lose most of the GOP). Never decode only to fill history.
- Keep ungraded pictures across grade changes and compatible trims/splits. Invalidate on relink, uncertain resolver replacement, device change and clear.

Surface budget matters more than entry count: each cloned hardware frame pins an FFmpeg pool slice, and today's `frames_held = Q + 4` has no history allowance. Use `fc-power`'s `composition_limits` and `held_per_run(Q)` in one session ledger covering active, opening, ready and idle decoders; reserve queue, cursor pair, retained picture and in-flight submissions first. Hardware history only within proven spare reservations at first; evict before refilling playback and before session reuse. If measurements justify longer GPU history, add a bounded same-device texture-copy pool in `fc-gpu-d3d11` with completion-aware reuse and no CPU download.

Ceiling: half of `frame_cache_bytes` (fc-power), the rest for thumbnails: 256 MiB plugged in, 128 MiB on battery, ≤ 64 MiB under memory pressure. Charge real plane strides or texture sizes; trim at once on profile changes; drop optional retention before compromising live playback.

Expected: nearby reverse steps and repeated sweeps hit with zero decoder work. Tests: VFR, duplicate timestamps, proxy offsets, relinking, bounded live surfaces, pressure transitions, complete release. `pausing_releases_decoded_frames` must distinguish queue release from budgeted history.

## 4. Keyframes while dragging fast

Built and measured on 2026-12-23; this section says what it does, not what was guessed before.

**What a provider offers.** `VideoSession::seek` stays exact. Two optional operations, which providers without them answer with `None`: `keyframes_around(time)`, about when the keyframes before and after a time show, from the file's index and without reading anything; and `keyframe_with(near, control)`, the keyframe nearest to a time decoded alone, with its real time. FFmpeg looks the places up in the demuxer's index, sends the decoder one packet and drains it, which gives the picture out at once, in software and on the renderer's device alike. Files without an index by time (transport streams) offer nothing, and dragging over them is as it was; one whose keyframe can't be decoded alone falls back to exact pictures.

**Where keyframes are shown.** Only while the playhead is dragged (`SeekIntent::Dragging`, paused), and only where the exact picture takes long:

- How much video a decoder gets through in a second is measured whenever it decodes 8 pictures or more, per kind of stream (decoder, path, picture size). Time counts as the file has it, from where decoding began to where it ended, as pictures may last from milliseconds to seconds. Half a group of pictures at that speed is what a picture takes on average. Where that is less than 60 ms, as with intra codecs, pictures are always exact. So are those of proxies, which are made to be fast enough, whatever else the machine is doing. Before anything is measured, pictures are exact, which measures it.
- Keyframes are shown when the playhead crosses more timeline in a second, over the last 100 ms, than the source decodes, and until it is half as fast as that. The design's "above 4×, below 2×" was wrong: what counts is the decoder. At drag speed *v*, decoder speed *s* and a group *G* long, exact pictures are about *v·G/2s* behind when they come, and the nearest keyframe is *G/4* away, so keyframes are nearer from *v = s/2* on and come more often than exact pictures from about *2s*. In between, *v = s*, is the limit, whatever the group. Over several layers it is one over the sum of their clip speeds by their decoders' speeds.
- Where the decoder only has to read on to the picture, less than half a group, the limit is as much higher as there is less to decode: a drag forward at about the decoder's speed shows picture after picture until it has fallen back. What takes less than 60 ms is always exact.
- The first move of a drag over a slow source waits for the second, or for the pause below: one move says nothing about speed, and an exact picture begun for it would only be cancelled, which takes as long as a few keyframes. A single slow move is up to 50 ms later for it, of the 300 ms and more it takes.

**When the exact picture comes.** On release at once, when the drag is slow enough, or when the playhead didn't move for 50 ms: pointers report every 8 to 17 ms while they move. That is one deadline on the decode thread's condition variable; without a drag there is none, and after the exact picture nothing is decoded.

**Which keyframe.** The nearest by source time. One before the clip's in point is shown: it is what the camera saw just before, and all there is of a short clip in a long group. One at or after the out point isn't, though it may be nearer: encoders start groups where the scene changes, so in a film cut into its shots it is the next shot's first picture. The index may list a keyframe a few frames before it shows, so the decoded picture's own time is looked at too. The picture of the same clip on screen stays when it is as near, so a slow part of the drag doesn't step back to a keyframe. A picture from the history is exact and is shown, except when it lies before the keyframe on screen that the playhead is coming to.

**Trims.** An edge that is dragged sets the timeline and asks for its frame with every move. The drag goes on over the new timeline, so trims show keyframes too, never one behind the edge. Two frames side by side (a roll, a slip) are always exact.

**What it never does.** A keyframe is a preview like the pictures of section 1: the playhead and the time code stay where the pointer is, no position is reported, it doesn't answer the request, isn't kept in the history, isn't on screen for `play`, and is only drawn while the playhead is over the same clips it was made for. Every layer is filled in, exact or near, and drawn with its grade, title and transition at the time asked for.

**Measured** with `framecut-bench --headless --script scrub --drags --file <film>` on 90 s of 4K 30p (the proxy 1080p) in 13 shots, 24 drags of 1.2 s at 0.5× to 64×, forward, back, to and fro, with stops and homing in, decoding in software on four cores shared with other work. "Before → after"; times are medians, the distance is the mean over the time dragged, on the timeline and whatever the shot:

| Film (keyframe every) | First new picture, ms | New pictures a second | Longest wait, ms | Picture to playhead, s | Release to exact, ms | Pictures decoded a move | Cores |
|---|---|---|---|---|---|---|---|
| H.264, 0.5 s | 139 → 102 | 7.8 → 11.7 | 369 → 193 | 4.5 → 2.2 | 250 → 238 | 1.2 → 0.5 | 2.4 → 1.3 |
| H.264, 1 s, open | 148 → 115 | 7.0 → 9.5 | 437 → 267 | 5.8 → 2.6 | 327 → 270 | 1.4 → 0.6 | 2.6 → 1.5 |
| H.264, 2 s | 161 → 111 | 7.1 → 9.3 | 537 → 363 | 6.1 → 2.4 | 345 → 412 | 1.8 → 0.9 | 2.7 → 1.6 |
| H.264, 10 s | 88 → 114 | 5.4 → 7.8 | 887 → 448 | 8.2 → 3.0 | 895 → 844 | 3.2 → 2.1 | 3.1 → 2.1 |
| HEVC 10-bit, 0.5 s | 158 → 128 | 5.5 → 8.0 | 402 → 251 | 5.6 → 3.9 | 324 → 346 | 0.9 → 0.4 | 2.8 → 1.5 |
| HEVC 10-bit, 1 s, open | 224 → 144 | 4.3 → 6.0 | 558 → 290 | 6.7 → 3.7 | 484 → 493 | 1.0 → 0.5 | 2.8 → 1.5 |
| HEVC 10-bit, 2 s | 258 → 137 | 2.8 → 5.5 | 840 → 417 | 8.8 → 3.7 | 934 → 1451 | 1.2 → 0.7 | 2.3 → 1.3 |
| HEVC 10-bit, 10 s | 52 → 284 | 4.1 → 4.1 | 1133 → 599 | 8.4 → 3.8 | 2795 → 3370 | 2.8 → 2.0 | 3.0 → 1.5 |
| 1080p H.264, 1 s | 26 → 27 | 33.0 → 32.7 | 89 → 94 | 0.9 → 0.9 | 11 → 4 | 4.3 → 4.3 | 1.7 → 1.7 |
| ProRes LT | 57 → 51 | 10.2 → 12.7 | 236 → 119 | 3.3 → 2.9 | 109 → 96 | 0.8 → 0.9 | 1.9 → 2.1 |

All drags ended with the exact picture. The first new picture is of the drags that showed one: before, over groups of ten seconds, only 15 to 18 of the 24 did, so the medians there say less than the rest. ProRes and the 1080p file showed no keyframes. The only steps back were to an exact picture where the drag stopped for a moment. `traces/<label>.drags.jsonl` has every move and picture of a run.

The times from release to the exact picture differ in the table mostly because the machine was busy, so the work was counted too, which load hardly changes: pictures decoded after the release, over the same drags before and after, taken in turns (mean difference ± standard error):

| Keyframe every | Drags | Pictures decoded after release | Difference | Release to exact |
|---|---|---|---|---|
| 2 s | 64 | 37 → 34 | −3 ± 2 | −0.08 ± 0.08 s of 1.3 s |
| 10 s | 112 | 114 → 121 | +7 ± 5 | +0.4 ± 0.3 s of 4.2 s |

No decoder was opened again. Over groups of two seconds the exact picture is as quick as it was. Over groups of ten it probably takes about 6 % more: before, the decoder was always on its way to an earlier place of the drag and could sometimes go on from there, for a fifth more processor time during the drag; a keyframe decoded alone takes its place in the stream. A keyframe being decoded at the release is finished first: one picture. Of the drags that showed a new picture both before and after, it came after 101 ms instead of 234 (2 s) and 125 instead of 160 (10 s); before, 13 of 64 and 51 of 112 showed none at all, now none and 6.

Not measured: hardware decoding. The speeds were measured with software decoding; on a hardware decoder pictures are timed as they are handed out, which includes waiting for the device, so look at the same bench with a camera's own files there.

J/K/L: `fc-app/src/workspace.rs:1315` maps J to a one-second back step and L to 1×; keep that until native rates exist, then rational-rate scheduling, reverse by decoding a GOP forward into bounded history, cancel on direction change, and advertise only implemented rates via `supports_rate`.

## 5. Newest grade bound at presentation

`produce()` (`engine.rs:972`) freezes `RenderLook` into `Queued`, and `same_picture()` compares all operations, so a grade commit can discard 18 queued frames at 60 fps.
- Queue ungraded pictures, source geometry/color and a stable `(program, ClipId)` look slot.
- A latest-value grade mailbox and an immutable appearance table; parse operations and load LUTs off the present thread; sample the newest compatible snapshot once right before drawing.
- Replace the paused-only `preview_grade()` (`fc-app/src/grading.rs:156`) and the separate platform regrade worker with engine overrides; commit, cancel and bypass atomically; one undo step.
- Grade-only updates keep epoch, run, decoded queue, opener and audio; one wake for a paused redraw; while playing, apply at the next due presentation.
- Structural trims/moves: evaluate the bounded queue outside the state lock, rebind compatible pictures across splits, keep the valid prefix, resume at the first missing picture or clock; keep health hysteresis and audio replacement.

Tests: full-queue grade drags with zero extra decodes, offscreen edits, delayed LUT loads, cancel/undo, split rebinding, real structural restarts (replace the grade-based restart test with a timing or source change).

## 6. Measure first, gate every step

`--headless --script scrub` in `fc-bench/src/script.rs`, reusing `cuts`, `OffscreenSink`, CPU and energy accounting: seeded random jumps, forward/reverse sweeps and short reversals across cuts at 30 and 60 Hz; ≥ 100 isolated warm exact seeks and ≥ 100 release points; repeat on the 200-clip, six-track stress project; separate cold resolution, warm misses and hits. A bounded interaction trace (separate from playback events): request id, submit time, expected source and PTS bracket, actual PTS, approximation, cancellation, cache hit, packet/frame counts including hidden preroll, grade revision, sink completion; superseded requests counted apart; a missing final completion fails the run.

| Gate | Target |
|---|---|
| Warm exact seek, release-to-exact | p95 < 80 ms |
| Grade response, paused and at 60 fps | p95 < 33 ms |
| Playing at 24 fps | next eligible frame, real latency reported |
| Exact history hit | zero decoded frames |
| Correct final pictures | 100 %, no stale completion |
| Playback after preroll | zero drops, skips, underflows, errors |
| CPU, hitches, energy | no regression vs a comparable baseline |

Report p50/p95, preview gaps, cancellation latency, decodes per request. Headless completion measures GPU submission; display latency and audio drift need owner-run device checks.

## Landing order

1. Interaction tracing and the baseline scrub bench.
2. Explicit scrub intent and engine-level cancellation.
3. FFmpeg cancellation and fallback recovery.
4. CPU history, then hardware reservations and bounded history.
5. Present-time grades and structural queue reuse.
6. Adaptive keyframe previews, then native shuttle rates.

Landed: 1 to 5, and the keyframes of 6. The history (`fc-playback/src/plan/history.rs`) keeps every picture a decoder returned or the cursor went past; the hidden preroll of a seek isn't in it yet, because providers don't hand it out, so the first step back over a stretch that was never shown still decodes.

After each engine stage run the exclusive 90 s `cuts` benches at 24 and 60 fps; for the final candidate, three warm passes per profile plus a sustained run.
