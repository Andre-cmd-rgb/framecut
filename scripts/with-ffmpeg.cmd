@echo off
rem Cargo runner on Windows: puts the pinned FFmpeg DLLs on PATH for `cargo run` and `cargo test`.
rem Configured in .cargo/config.toml. Release packages ship the DLLs next to Framecut.exe instead.
set "PATH=%~dp0..\third_party\ffmpeg\bin;%PATH%"
%*
