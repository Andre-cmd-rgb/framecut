//! Packaging only: embeds the Framecut icon as resource 1 of the Windows executable, which is
//! where GPUI's Windows backend looks for the window and taskbar icon. Other platforms take the
//! icon from their app bundle or desktop file, so this does nothing there.
//!
//! When scripts/package.ps1 builds (`FRAMECUT_PACKAGE=1`), the app is also linked with
//! `/DEPENDENTLOADFLAG:0xA00`: Windows resolves its imports (the FFmpeg DLLs) only from the
//! app's own folder and System32, never from the current folder or `PATH`, where another
//! FFmpeg build often is. Everyday builds keep the default, because `cargo run` and the test
//! runner find FFmpeg through `PATH` (scripts/with-ffmpeg.cmd).

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FRAMECUT_PACKAGE");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var_os("FRAMECUT_PACKAGE").is_some_and(|v| v == "1")
    {
        // LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32.
        println!("cargo:rustc-link-arg-bin=framecut=/DEPENDENTLOADFLAG:0xA00");
    }
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets this"));
    let icon = manifest_dir.join("../../assets/framecut.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let icon = fs::canonicalize(&icon).expect("assets/framecut.ico exists");
    // `canonicalize` returns a verbatim path (\\?\C:\...), which the resource compiler rejects.
    let icon = icon.display().to_string();
    let icon = icon
        .strip_prefix(r"\\?\")
        .unwrap_or(&icon)
        .replace('\\', "\\\\");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("cargo sets this"));
    let rc = out_dir.join("framecut.rc");
    fs::write(&rc, format!("1 ICON \"{icon}\"\n")).expect("write framecut.rc");
    embed_resource::compile_for(&rc, ["framecut"], embed_resource::NONE)
        .manifest_optional()
        .expect("compile the icon resource");
}
