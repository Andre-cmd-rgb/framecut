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

Optional provider operation `preview_keyframe(target, control)` returning a picture with its real PTS; `VideoSession::seek` stays exact. In FFmpeg: backward seek, decode until a usable keyframe is verified; learn keyframe spacing from observed timestamps and index entries; prefer the closest known usable keyframe, else the preceding one; keep the B-frame correction for the exact refinement.

Heuristics to measure:
- Prefer an exact history hit or a cheap sequential advance.
- Approximate after two moving requests above 4× timeline speed when predicted exact work exceeds one input interval (cost from observed GOP spacing, distance, decode timings).
- Leave below 2×, on release, or after 40–60 ms without movement (one interruptible condvar deadline).
- Reuse the same preview within a GOP. Requested playhead and displayed PTS stay separate. An approximate picture never satisfies exact routing and never becomes the frame playback resumes from.

Tests: rapid reversals, cuts, long/short GOPs, missing indexes, release during decode, exact recovery; measure preview freshness apart from refinement latency.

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

Landed: 1 to 5. The history (`fc-playback/src/plan/history.rs`) keeps every picture a decoder returned or the cursor went past; the hidden preroll of a seek isn't in it yet, because providers don't hand it out, so the first step back over a stretch that was never shown still decodes.

After each engine stage run the exclusive 90 s `cuts` benches at 24 and 60 fps; for the final candidate, three warm passes per profile plus a sustained run.
