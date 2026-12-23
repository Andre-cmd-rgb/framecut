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

This PC builds nothing (see [Checking a change](#checking-a-change)): it needs Git, the GitHub CLI (`gh`, signed in) and FFmpeg (step 3) to run downloaded binaries. Steps 1, 2 and 4 are for machines that build.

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
| `fc-platform` | OS adapters: power monitor, machine info, energy meters, keeping the screen on, and the file operations saves and exports need (holds, renames that never replace, file identity, free space, the largest file a disk takes) | `fc-power` |
| `fc-ffmpeg` | FFmpeg provider: probe, software and hardware decode (on the renderer's device), audio, verified encoders and the MP4/MOV writer | `fc-core`, `fc-media` |
| `fc-catalog` | Media catalog: folder import, probe cache, proxy pairing and verification, recording days, input profile suggestion, thumbnails, relinking | `fc-core`, `fc-media`, `fc-color`, `fc-power` |
| `fc-audio` | Audio output (cpal), lock-free sample ring (queued audio swapped without stopping the clock), audio and monotonic clocks, exact resampling for speeds and sample rates, mix kernel | `fc-core`, `fc-media` |
| `fc-waveform` | Audio waveform summaries: multi-level min/max/RMS per channel, disk cache, prioritized background service that obeys the power profile | `fc-core`, `fc-media`, `fc-power` |
| `fc-titles` | Titles and lower thirds: versioned `TitleSpec`, layout in the safe area, shaping and antialiased rasterization with the bundled Inter font (OFL), premultiplied Rec.709 images, cache, fades | `fc-core` |
| `fc-diag` | Rotating logs, panic markers, redacted diagnostic bundles | — |
| `fc-render` | Portable rendering description: the grade shader (`shaders/grade.wgsl`), shader parameters, plane layouts, viewer geometry, a CPU mirror of the shader | `fc-color`, `fc-media` |
| `fc-playback` | Playback engine: decode, present and opener threads, decoder lifetime, at-risk health and preview step-down, audio feed, clocks, timeline audio mixing, source resolution, traces | `fc-core`, `fc-timeline`, `fc-media`, `fc-render`, `fc-color`, `fc-titles`, `fc-audio`, `fc-power` |
| `fc-gpu-d3d11` | Windows adapter: D3D11 device shared with decoders, zero-copy frame import, grade renderer, viewer child window with its own swap chain, offscreen sink and 16-bit readback | `fc-core`, `fc-media`, `fc-color`, `fc-titles`, `fc-render`, `fc-playback` |
| `fc-export` | Export: presets, encoder availability, a check of the whole job that reports every problem before anything is written, original-quality rendering of the same frame plans as playback through a `FrameRenderer` (D3D11 glue in `d3d11.rs`, `fc-render`'s CPU mirror in `cpu.rs`), timeline audio, validation by probing, publish after validation, progress and cancel, sweeping crashed exports' files | `fc-core`, `fc-timeline`, `fc-media`, `fc-playback`, `fc-render`, `fc-color`, `fc-titles`, `fc-power`; on Windows `fc-gpu-d3d11` |
| `fc-export-cli` | `framecut-export`: headless export of scripted test timelines with speed, CPU and validation reports | most crates |
| `fc-bench` | `framecut-bench`: scripted playback runs (optionally editing while playing) with traces, CPU and battery energy, regression check | most crates |
| `fc-app` | `framecut`: the GPUI desktop app | most crates |
| `fc-installer` | Windows distribution: the per-user setup and `uninstall.exe` (install, update, repair, uninstall; HKCU registration, Start menu, `.framecut`), the launcher `Framecut.exe` that checks `app\` against `manifest.txt` and explains loader failures, and `framecut-pack` (manifest, single-file setup, Rust crate notices). See [docs/installer.md](docs/installer.md) | — (Windows only) |

The shader is written once in WGSL and translated by naga at build time (HLSL today; `build.rs` also checks MSL and SPIR-V so ports stay possible). A port to macOS or Linux adds an adapter like `fc-gpu-d3d11` (Metal or Vulkan import and presentation) and a power reader in `fc-platform`; nothing else changes.

## Checking a change

Nothing compiles on this PC (the owner's rule: builds make it hot, loud and unusable). GitHub builds, tests and lints everything; this PC only runs what it downloads.

```
scripts/remote.sh -- <your paths>                                     # nextest, clippy -D warnings, macOS cross-check (Linux)
scripts/remote.sh --windows -- <your paths>                           # also Windows: cfg(windows) code, Windows-only crates
scripts/remote.sh --artifact tests --crates "fc-x" -- <your paths>    # test archive, for footage and GPU tests...
scripts/run-tests.sh target/remote-artifacts/tests-<id> [filters]     # ...run here, without compiling
scripts/remote.sh --artifact release -- <your paths>                  # framecut, framecut-bench, framecut-export, examples
scripts/remote.sh --artifact package -- <your paths>                  # scripts/package.ps1's zip
```

`remote.sh` builds HEAD plus only your paths (include `Cargo.lock` when you add dependencies; builds are `--locked`). **Check exactly the files you will commit:** a check that also passes someone else's uncommitted file proves nothing about your commit, and a commit that needs another agent's uncommitted code breaks `main` for everyone. `scripts/commit.sh` enforces it: it refuses code with no passing check of those exact contents, and refuses when code the commit builds on (its crates, their workspace dependencies, `Cargo.toml`/`Cargo.lock`) changed on `main` since the check. Re-run the check then; one check may cover several smaller commits. It checks the crates owning them plus their dependents (`--dry-run` shows them), prints failing tests and the first compiler errors, and prints the folder an artifact was downloaded to. Run it in the background; several can run at once. Tests that need footage skip when `media/` is missing (it never leaves this PC), and GPU tests run on the runner's CPU rasterizer (WARP), not a real GPU: before committing a crate that has them, run its test archive here once. Run downloaded programs with FFmpeg's DLLs on the path: `scripts/with-ffmpeg.cmd <exe> ...`.

Playback and power changes must also run the bench and compare against the last saved trace. A regression in dropped frames, underflows, hitches or energy blocks the change:

```
scripts/remote.sh --artifact release -- <your paths>
scripts/heavy.sh --exclusive scripts/with-ffmpeg.cmd target/remote-artifacts/release-<id>/framecut-bench.exe --headless --script cuts --fps 24 --seconds 90
scripts/heavy.sh --exclusive scripts/with-ffmpeg.cmd target/remote-artifacts/release-<id>/framecut-bench.exe --headless --script cuts --fps 60 --seconds 90
```

It writes `traces/<label>.jsonl` and `traces/<label>.summary.json` and exits with code 2 on a regression. Without `--headless` it opens a window and plays sound; only the owner runs that (presentation timing and battery energy need the real display and a battery).

## Working in parallel

- **`TODO.md` is the tracker, kept by the coordinator.** Read it to see what's done, running and next. Don't edit it; put new findings and leftovers in your final report instead.
- **This PC only runs prebuilt binaries, through the queue.** `scripts/heavy.sh <command>` runs test archives (through `scripts/run-tests.sh`), benches, exports and app checks one or two at a time, with a 3-minute cooldown after each so the chassis cools down (`FRAMECUT_HEAVY_COOLDOWN` seconds); timing-sensitive runs use `--exclusive`. It refuses cargo builds, tests, lints and `cargo run`. Batch related runs into one call, start it in the background with a long timeout and keep working. `--status` shows the queue. A plain `kill` of a waiting `heavy.sh` doesn't stop a command it already started: kill the tree (`taskkill //T //F //PID <winpid>`, the Windows pid from `ps -W`).
- **Replacing a script someone may be running** (`heavy.sh`, `remote.sh`, `run-tests.sh`): write a new file and rename it over. On Windows a rename doesn't protect a running copy, so these scripts are wrapped as `main() { ... }; main "$@"; exit $?` (bash parses the whole file first); keep that wrapper, with the `exit` on the same line.
- Stay inside the crate you own for the task. If you need a change in a shared contract, make it in the same change as every implementation, or ask.
- Run `cargo fmt -p <crate>`, not a workspace-wide format, while others are working.
- **Commit only your paths, with `scripts/commit.sh`:** `scripts/commit.sh -m "fc-x: subject" [-m "body"] -- <your paths>` (`--no-check` skips the check guard; say why in the message). Others' files sit modified in the same checkout, and a plain `git commit` (even from a private index) can silently undo another agent's commit when two commits race; the script builds on the HEAD it read and moves the branch only if nobody committed meanwhile. Never `git add` to the shared index, never `git reset --soft`/`--hard` or `--amend` (others commit on the same branch), and don't push; the coordinator does.
- A new crate needs its `Cargo.toml` and `src/lib.rs` written together: the workspace loads every member under `crates/`, so a half-created crate breaks everyone's build.

## Packaging (Windows)

```
powershell -ExecutionPolicy Bypass -File scripts/package.ps1
```

On GitHub, not here: `scripts/remote.sh --artifact package -- <your paths>` runs it and downloads the result. Builds `framecut.exe` and `fc-installer` with a static C runtime (in `target/package`), lays out the installation in `dist/Framecut/` (launcher, `app\` with only the FFmpeg DLLs the app imports, licenses and notices, `manifest.txt`), and writes `dist/Framecut-windows-x64.zip` and the per-user installer `dist/Framecut-Setup-windows-x64.exe`; signing is optional ([docs/installer.md](docs/installer.md#signing-owner)). `scripts/installer-test.ps1` tests install, the launcher's DLL diagnosis, repair, update and uninstall from the downloaded package (through `scripts/screen.sh`), `scripts/sandbox-test.ps1` does it in Windows Sandbox. The release checks in [PLAN.md](PLAN.md#release-checks) run against that folder on a clean machine.
