//! Windows resources for the two shipped executables: the Framecut icon, version information
//! and the application manifest (`res/app.manifest`: run as the invoking user, common controls
//! 6 for task dialogs, per-monitor DPI, long paths). Without the manifest Windows would ask
//! for administrator rights for anything named "setup". Packaging checks the manifest is in
//! (scripts/package.ps1), so a machine without the resource compiler still builds the crate.
//!
//! Also links both with `/DEPENDENTLOADFLAG:0x800`: their imports load only from System32,
//! so a DLL planted next to a downloaded setup can't be loaded into it.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const SHIPPED: [(&str, &str); 2] = [
    ("framecut-setup", "Framecut Setup"),
    ("framecut-launcher", "Framecut"),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets this"));
    let icon = manifest_dir.join("../../assets/framecut.ico");
    let app_manifest = manifest_dir.join("res/app.manifest");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", app_manifest.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets this");
    let numbers = version_numbers(&version);
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("cargo sets this"));
    for (bin, description) in SHIPPED {
        let rc = out_dir.join(format!("{bin}.rc"));
        fs::write(
            &rc,
            resource_script(bin, description, &version, numbers, &icon, &app_manifest),
        )
        .expect("write the resource script");
        if let Err(e) =
            embed_resource::compile_for(&rc, [bin], embed_resource::NONE).manifest_optional()
        {
            panic!("compile the resources of {bin}: {e}");
        }
        println!("cargo:rustc-link-arg-bin={bin}=/DEPENDENTLOADFLAG:0x800");
    }
}

/// `1.2.3-beta` → `1,2,3,0`.
fn version_numbers(version: &str) -> [u16; 4] {
    let core = version.split(['-', '+']).next().unwrap_or("");
    let mut out = [0u16; 4];
    for (slot, part) in out.iter_mut().zip(core.split('.')) {
        *slot = part.parse().unwrap_or(0);
    }
    out
}

fn rc_path(path: &Path) -> String {
    let path = fs::canonicalize(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let path = path.display().to_string();
    // `canonicalize` returns a verbatim path (\\?\C:\...), which the resource compiler rejects.
    path.strip_prefix(r"\\?\")
        .unwrap_or(&path)
        .replace('\\', "\\\\")
}

fn resource_script(
    bin: &str,
    description: &str,
    version: &str,
    n: [u16; 4],
    icon: &Path,
    app_manifest: &Path,
) -> String {
    let icon = rc_path(icon);
    let app_manifest = rc_path(app_manifest);
    let numbers = format!("{},{},{},{}", n[0], n[1], n[2], n[3]);
    format!(
        r#"1 ICON "{icon}"
1 24 "{app_manifest}"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "{description}"
      VALUE "ProductName", "Framecut"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "{bin}.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}
