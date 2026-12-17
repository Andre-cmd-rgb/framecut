@echo off
rem Cargo runner on Windows: puts the pinned FFmpeg DLLs on PATH for `cargo run` and `cargo test`.
rem Configured in .cargo/config.toml. Release packages ship the DLLs next to Framecut.exe instead.
rem
rem The program path is made absolute first: with a relative CARGO_TARGET_DIR cargo passes a
rem path like target/agent-x\debug\app.exe, and cmd reads the "/a..." part as a switch.
setlocal
set "PATH=%~dp0..\third_party\ffmpeg\bin;%PATH%"
set "FC_EXE=%~f1"
set "FC_ARGS="
shift
:collect
if "%~1"=="" goto run
set FC_ARGS=%FC_ARGS% %1
shift
goto collect
:run
"%FC_EXE%"%FC_ARGS%
exit /b %ERRORLEVEL%
