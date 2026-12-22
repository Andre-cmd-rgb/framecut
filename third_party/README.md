# Third-party components

## FFmpeg

| | |
|---|---|
| Version | FFmpeg 9.1 release branch, `n9.1-54-gc04ebf51dc` (libavcodec 63, libavformat 63, libavutil 61) |
| Build | [FFmpeg-Builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds) `win64-lgpl-shared` and `linux64-lgpl-shared`, autobuild `2026-12-17-12-44` |
| License | LGPL v3 (`--enable-version3`), no GPL components (`--disable-libx264 --disable-libx265`) |
| Pin | [`ffmpeg.pin`](ffmpeg.pin): version, source commits, download addresses and SHA-256 checksums |
| Rust bindings | `ffmpeg-next` 9.1.0 / `ffmpeg-sys-next` 9.1.1, generated at build time with bindgen |

Get it with `powershell -ExecutionPolicy Bypass -File scripts/fetch-ffmpeg.ps1` (Linux: `bash scripts/fetch-ffmpeg.sh`). It lands in `third_party/ffmpeg/` (`bin/`, `include/`, `lib/`), which is gitignored. `.cargo/config.toml` points `FFMPEG_DIR` at it, and on Windows the cargo runner `scripts/with-ffmpeg.cmd` puts `bin/` on `PATH` for `cargo run` and `cargo test`.

The bindings need libclang at build time. On Windows install LLVM (`winget install LLVM.LLVM`); bindgen finds it in `C:\Program Files\LLVM\bin`, or set `LIBCLANG_PATH`.

**This is a stopgap.** It is a large general-purpose build (networking, many external libraries). Before a public release, replace it with our own minimal LGPL build as described in [ARCHITECTURE.md](../ARCHITECTURE.md#ffmpeg-integration-and-packaging).

**What ships with it.** The package's `licenses\` holds FFmpeg's LGPLv3 and the GPLv3 it builds on, `FFmpeg-SOURCE.txt` (exact version, source, build options; written by `scripts/package.ps1`) and `FFmpeg-LIBRARIES.txt`: [`ffmpeg-libraries.txt`](ffmpeg-libraries.txt), the libraries compiled into the build with their source and license texts, made by `scripts/ffmpeg-notices.sh`.

**Ports.** macOS needs a separate build (for example Homebrew for development, our own build for release). Use the same `include/` + `lib/` layout in `third_party/ffmpeg/`, or point `FFMPEG_DIR` elsewhere.

### The pin

`ffmpeg.pin` is the only place that names the build. The fetch scripts, the packaging script and every workflow (through `.github/actions/ffmpeg`) read it; nothing else repeats an address or a checksum. A download counts only if it has the pinned SHA-256, wherever it came from. The fetch scripts use, in this order: `third_party/ffmpeg.zip` (Linux: `ffmpeg.tar.xz`) if it is the pinned file, `FFMPEG_URL`, `FFMPEG_MIRROR`. Workflows look in the Actions cache first.

### Keeping the pinned build available

FFmpeg-Builds keeps its last 14 daily builds, and the last build of each month for two years. A pin on any other day stops downloading about two weeks later, and the Actions cache only bridges that while something uses it every week. So after moving the pin, and before those 14 days are over, run the workflow **Mirror FFmpeg** once (Actions > Mirror FFmpeg > Run workflow). It publishes the two checked archives and FFmpeg's source as a pre-release of this repository, at the address `FFMPEG_MIRROR` names. By hand, from a checkout that still has or gets the files:

```text
bash scripts/fetch-ffmpeg.sh --archive win64 out && bash scripts/fetch-ffmpeg.sh --archive linux64 out
gh release create ffmpeg-<version> out/* --prerelease --latest=false
```

### Moving the pin

1. Pick a build on [the releases page](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases): the same release branch unless the Rust bindings move too, and preferably the last build of a month. Take `win64-lgpl-shared` and `linux64-lgpl-shared` from the same build; never a `gpl` or `nonfree` one.
2. Change every value in `ffmpeg.pin`. `FFMPEG_COMMIT` is the full hash of the commit in the version, `FFMPEG_BUILDS_COMMIT` the commit the autobuild tag points to (`git ls-remote --tags https://github.com/FFmpeg-Builds/FFmpeg-Builds`), the checksums are in the release's `checksums.sha256`. Change the table above, then run `bash scripts/ffmpeg-notices.sh` (needs network access) and commit `ffmpeg-libraries.txt`: `scripts/package.ps1` refuses one made for another build.
3. Run the fetch script, the whole test suite, the bench and the package job; `scripts/package.ps1` refuses DLLs that aren't the pinned version or have GPL or nonfree parts.
4. Run **Mirror FFmpeg** if the build isn't a month's last.
