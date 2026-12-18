# Working on Framecut

Notes for anyone changing the code, human or agent. Read [README.md](README.md) for goals, [ARCHITECTURE.md](ARCHITECTURE.md) for module boundaries and [PLAN.md](PLAN.md) for milestones.

## Rules that matter most

- **Standalone.** Framecut depends on no other app's code, crates or tools. Third-party crates are fine; keep them few.
- **Efficient in every power state.** Do only needed work, then go idle. No polling, no busy loops, no redraws when nothing changed. Plugged in raises ceilings; it never adds wasted work. Power decisions come from `fc-power`; no other module checks the battery.
- **Portable core.** Only platform adapter crates (`fc-platform`, `fc-gpu-d3d11`, and the app's startup wiring) call OS APIs or use `cfg(target_os)`. One exception: `fc-ffmpeg` shares the renderer's D3D11 device behind `cfg(windows)`, because FFmpeg's hardware context headers differ per OS. Everything else must compile for Windows, macOS and Linux (`cargo check-portable`, `cargo check-portable-linux`).
- **No vendor, codec or OS names in the engine.** Providers and adapters register at startup; the engine asks registries.
- **Shared contracts.** Changing a type in `fc-core` or `fc-media` (or any crate other crates depend on) means updating its tests and every implementation in the same change.
- **Exact time.** Use `fc_core::Time`, `TimeBase` and `FrameRate`. Never time media with floats or frame counts times nominal rate; use presentation timestamps.
- **Footage is read-only and out of git.** See [testdata/README.md](testdata/README.md). The owner's originals live outside the repo and must never be touched.
- **Headless by default; the screen is one-at-a-time.** The owner may be using this machine. Open windows, launch the app, take screenshots or play sound only when the owner has allowed screen use, and only through `scripts/screen.sh` (one holder machine-wide, first come, first served). Hold it for a whole visual check and close every window you opened before releasing it. Benches run with `--headless` unless a windowed run is the point; tests that would make sound are opt-in (`FRAMECUT_DEVICE_TESTS=1`).

## Setup (Windows)

1. Rust (stable, edition 2024) and the MSVC build tools.
2. LLVM for bindgen: `winget install LLVM.LLVM`.
3. FFmpeg: `powershell -ExecutionPolicy Bypass -File scripts/fetch-ffmpeg.ps1` (see [third_party/README.md](third_party/README.md)).
4. Optional, for portability checks: `rustup target add x86_64-unknown-linux-gnu aarch64-apple-darwin`.

`cargo run` and `cargo test` find the FFmpeg DLLs through the runner in `.cargo/config.toml`.

## Crates

| Crate | Owns | Depends on |
|---|---|---|
| `fc-core` | Exact rational time, time bases, frame rates, stable IDs | — |
| `fc-timeline` | Project, sequences, tracks, clips, edits, undo, versioned saves | `fc-core` |
| `fc-media` | Provider contracts: source descriptions, frames, audio blocks, encoders and writers, registry | `fc-core` |
| `fc-color` | CPU reference color math: YUV matrices, primaries, transfer curves, input profiles, `.cube` LUTs | — |
| `fc-power` | Efficiency-first power policy and profiles | — |
| `fc-platform` | OS adapters: power monitor and machine info (Windows now) | `fc-power` |
| `fc-ffmpeg` | FFmpeg provider: probe, software and hardware decode (on the renderer's device), audio, verified encoders and the MP4/MOV writer | `fc-core`, `fc-media` |
| `fc-catalog` | Media catalog: folder import, probe cache, proxy pairing and verification, recording days, input profile suggestion, thumbnails, relinking | `fc-media`, `fc-color`, `fc-power` |
| `fc-audio` | Audio output (cpal), lock-free sample ring (queued audio swapped without stopping the clock), audio and monotonic clocks, mixer | `fc-media` |
| `fc-waveform` | Audio waveform summaries: multi-level min/max/RMS per channel, disk cache, prioritized background service that obeys the power profile | `fc-media`, `fc-power` |
| `fc-titles` | Titles and lower thirds: versioned `TitleSpec`, layout in the safe area, shaping and antialiased rasterization with the bundled Inter font (OFL), premultiplied Rec.709 images, cache, fades | `fc-core` |
| `fc-render` | Portable rendering description: the grade shader (`shaders/grade.wgsl`), shader parameters, plane layouts, viewer geometry, a CPU mirror of the shader | `fc-color`, `fc-media` |
| `fc-playback` | Playback engine: decode, present and opener threads, decoder lifetime, at-risk health and preview step-down, audio feed, clocks, timeline audio mixing, source resolution, traces | `fc-timeline`, `fc-media`, `fc-render`, `fc-audio`, `fc-power` |
| `fc-gpu-d3d11` | Windows adapter: D3D11 device shared with decoders, zero-copy frame import, grade renderer, viewer child window with its own swap chain, offscreen sink and 16-bit readback | `fc-render`, `fc-playback` |
| `fc-export` | Export: presets, encoder availability, original-quality render jobs through a `FrameRenderer`, timeline audio, validation by probing, publish after validation, progress and cancel (D3D11 glue in `d3d11.rs`) | `fc-timeline`, `fc-media`, `fc-playback`, `fc-render`, `fc-power` |
| `fc-export-cli` | `framecut-export`: headless export of scripted test timelines with speed, CPU and validation reports | most crates |
| `fc-bench` | `framecut-bench`: scripted playback runs (optionally editing while playing) with traces, CPU and battery energy, regression check | most crates |
| `fc-app` | `framecut`: the GPUI desktop app | most crates |

The shader is written once in WGSL and translated by naga at build time (HLSL today; `build.rs` also checks MSL and SPIR-V so ports stay possible). A port to macOS or Linux adds an adapter like `fc-gpu-d3d11` (Metal or Vulkan import and presentation) and a power reader in `fc-platform`; nothing else changes.

## Checking a change

```
cargo test -p <crate>               # the crate you changed
cargo clippy -p <crate> --all-targets
cargo test                          # everything, before you finish
cargo check-portable                # crates still build for macOS
cargo check-portable-linux          # and for Linux (crates without ALSA)
```

Tests that need footage skip when `media/` is missing. Tests that need a GPU or a battery say so in their name and skip when the hardware is absent.

Playback and power changes must also run the bench and compare against the last saved trace. A regression in dropped frames, underflows, hitches or energy blocks the change:

```
cargo run --release -p fc-bench -- --headless --script cuts --fps 24 --seconds 90
cargo run --release -p fc-bench -- --headless --script cuts --fps 60 --seconds 90
```

It writes `traces/<label>.jsonl` and `traces/<label>.summary.json` and exits with code 2 on a regression. Without `--headless` it opens a window and plays sound; only the owner runs that (presentation timing and battery energy need the real display and a battery).

## Working in parallel

- **`TODO.md` is the tracker, kept by the coordinator.** Read it to see what's done, running and next. Don't edit it; put new findings and leftovers in your final report instead.
- **Heavy commands go through the queue.** Wrap every cargo build, test, clippy, bench or export run in `scripts/heavy.sh` (e.g. `scripts/heavy.sh cargo test -p fc-timeline`). At most two run at once, first come, first served. After any heavy command finishes, the next one waits out a **3-minute cooldown** so the laptop's chassis cools down (the owner's rule; `FRAMECUT_HEAVY_COOLDOWN` seconds). So batch related steps into one call and pay it once, e.g. `scripts/heavy.sh bash -c 'cargo test -p fc-x && cargo clippy -p fc-x --all-targets -- -D warnings'`, and don't split a check into many small runs. Start them in the background with a long timeout (waits can take a while) and keep working; only block when you have nothing else to do. Timing-sensitive runs (benches) use `scripts/heavy.sh --exclusive` so nothing else runs beside them. `scripts/heavy.sh --status` shows the queue and the cooldown. Never edit `scripts/heavy.sh` in place (running copies read it from disk); write a new file and rename it over.
- **Check portable crates remotely.** For build, test and clippy iterations use `scripts/remote.sh [--crates "fc-a fc-b"] -- <your paths>`: it checks HEAD plus only your paths on a GitHub Linux runner (nextest, clippy `-D warnings` and a macOS cross-check; crates default to those owning the paths plus their dependents, `--dry-run` shows them), deletes its `check/*` branch and exits non-zero on failure. Run it in the background; several agents can run at once and it costs no laptop time. Minutes are billed, so batch fixes before re-checking; once the daily budget is spent it exits 75 (`--status` shows today's spend) and you fall back to `scripts/heavy.sh`. Keep `scripts/heavy.sh` for benches, footage tests, GPU and visual checks, and Windows-only crates (`fc-gpu-d3d11`, `fc-app`, `fc-bench`, `fc-export-cli`) unless `--windows` (2x minutes) is worth it. Before committing a crate with footage or GPU tests, run its tests locally once.
- Stay inside the crate you own for the task. If you need a change in a shared contract, make it in the same change as every implementation, or ask.
- Run `cargo fmt -p <crate>`, not a workspace-wide format, while others are working.
- **Commit only your paths, with `scripts/commit.sh`:** `scripts/commit.sh -m "fc-x: subject" [-m "body"] -- <your paths>`. Others' files sit modified in the same checkout, and a plain `git commit` (even from a private index) can silently undo another agent's commit when two commits race; the script builds on the HEAD it read and moves the branch only if nobody committed meanwhile. Never `git add` to the shared index, never `git reset --soft`/`--hard` or `--amend` (others commit on the same branch), and don't push; the coordinator does.
- A new crate needs its `Cargo.toml` and `src/lib.rs` written together: the workspace loads every member under `crates/`, so a half-created crate breaks everyone's build.

## Packaging (Windows)

```
powershell -ExecutionPolicy Bypass -File scripts/package.ps1
```

Builds `framecut.exe` with a static C runtime (in `target/package`), copies only the FFmpeg DLLs it imports (found by reading the PE import tables), adds FFmpeg's license, and writes `dist/Framecut/` and `dist/Framecut-windows-x64.zip`. The release checks in [PLAN.md](PLAN.md#release-checks) run against that folder on a clean machine.
