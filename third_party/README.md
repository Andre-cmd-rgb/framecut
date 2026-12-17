# Third-party components

## FFmpeg

| | |
|---|---|
| Version | FFmpeg 9.1 release branch, `n9.1-54-gc04ebf51dc` (libavcodec 63, libavformat 63, libavutil 61) |
| Build | [FFmpeg-Builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds) `win64-lgpl-shared`, autobuild `2026-12-17-12-44` |
| License | LGPL v3 (`--enable-version3`), no GPL components (`--disable-libx264 --disable-libx265`) |
| SHA-256 | `fa251a7ea45e3055748c08bd35d783633b1b95eaffc27956e8e59b236b3311c5` |
| Rust bindings | `ffmpeg-next` 9.1.0 / `ffmpeg-sys-next` 9.1.1, generated at build time with bindgen |

Get it with `powershell -ExecutionPolicy Bypass -File scripts/fetch-ffmpeg.ps1`. It lands in `third_party/ffmpeg/` (`bin/`, `include/`, `lib/`), which is gitignored. `.cargo/config.toml` points `FFMPEG_DIR` at it, and on Windows the cargo runner `scripts/with-ffmpeg.cmd` puts `bin/` on `PATH` for `cargo run` and `cargo test`.

The bindings need libclang at build time. On Windows install LLVM (`winget install LLVM.LLVM`); bindgen finds it in `C:\Program Files\LLVM\bin`, or set `LIBCLANG_PATH`.

**This is a stopgap.** It is a large general-purpose build (networking, many external libraries). Before a public release, replace it with our own minimal LGPL build as described in [ARCHITECTURE.md](../ARCHITECTURE.md#ffmpeg-integration-and-packaging), and ship its notices and source.

**Ports.** FFmpeg-Builds also publishes `linux64-lgpl-shared`. macOS needs a separate build (for example Homebrew for development, our own build for release). Use the same `include/` + `lib/` layout in `third_party/ffmpeg/`, or point `FFMPEG_DIR` elsewhere.
