//! Packaging only: embeds the Framecut icon as resource 1 of the Windows executable, which is
//! where GPUI's Windows backend looks for the window and taskbar icon. Other platforms take the
//! icon from their app bundle or desktop file, so this does nothing there.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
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
