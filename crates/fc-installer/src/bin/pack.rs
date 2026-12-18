//! `framecut-pack`: the packaging steps scripts/package.ps1 runs. Not shipped.
//!
//! ```text
//! framecut-pack manifest <folder> [--version <v>]
//!     Writes <folder>\manifest.txt: every file's size and SHA-256.
//! framecut-pack setup --stub <framecut-setup.exe> --dir <folder> --out <setup.exe> [--level 0-9]
//!     Writes the single-file setup: the stub's bare image plus the folder's files (as named by
//!     its manifest, which is checked first). Sign the result afterwards, never before.
//! framecut-pack verify <setup.exe>
//!     Unpacks every file in memory and checks its SHA-256.
//! framecut-pack notices --out <file> [--manifest-path Cargo.toml] [--target <triple>] [--root <package>]...
//!     License notices of the Rust crates the root packages link (default fc-app and
//!     fc-installer, for x86_64-pc-windows-msvc), read from `cargo metadata`.
//! ```

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use fc_installer::manifest::{Manifest, hex};
use fc_installer::payload::{self, Payload};
use fc_installer::{layout, notices};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("manifest") => manifest(&args[1..]),
        Some("setup") => setup(&args[1..]),
        Some("verify") => verify(&args[1..]),
        Some("notices") => rust_notices(&args[1..]),
        _ => {
            Err("usage: framecut-pack manifest|setup|verify|notices … (see src/bin/pack.rs)".into())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("framecut-pack: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `--name value` options and positional arguments.
struct Args {
    positional: Vec<String>,
    options: Vec<(String, String)>,
}

impl Args {
    fn parse(args: &[String], names: &[&str]) -> Result<Args, String> {
        let mut out = Args {
            positional: Vec::new(),
            options: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if let Some(name) = a.strip_prefix("--") {
                if !names.contains(&name) {
                    return Err(format!("unknown option --{name}"));
                }
                let value = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                out.options.push((name.to_string(), value.clone()));
            } else {
                out.positional.push(a.clone());
            }
        }
        Ok(out)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, name: &str) -> Vec<&str> {
        self.options
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn require(&self, name: &str) -> Result<&str, String> {
        self.get(name)
            .ok_or_else(|| format!("--{name} is required"))
    }
}

fn manifest(args: &[String]) -> Result<(), String> {
    let a = Args::parse(args, &["version"])?;
    let [dir] = a.positional.as_slice() else {
        return Err("usage: framecut-pack manifest <folder>".into());
    };
    let dir = PathBuf::from(dir);
    let version = a.get("version").unwrap_or(env!("CARGO_PKG_VERSION"));
    let manifest = Manifest::scan(&dir, version).map_err(|e| e.to_string())?;
    let path = layout::fixed(layout::MANIFEST).under(&dir);
    std::fs::write(&path, manifest.to_text()).map_err(|e| format!("{}: {e}", path.display()))?;
    println!(
        "{}: {} files, {} bytes, version {version}",
        path.display(),
        manifest.entries.len(),
        manifest.total_size()
    );
    Ok(())
}

fn setup(args: &[String]) -> Result<(), String> {
    let a = Args::parse(args, &["stub", "dir", "out", "level"])?;
    let stub = std::fs::read(a.require("stub")?)
        .map_err(|e| format!("{}: {e}", a.require("stub").unwrap_or("")))?;
    let dir = PathBuf::from(a.require("dir")?);
    let out = PathBuf::from(a.require("out")?);
    let level: u32 = a
        .get("level")
        .unwrap_or("9")
        .parse()
        .map_err(|_| "--level is 0 to 9".to_string())?;
    let packing = Manifest::packing_list(&dir).map_err(|e| e.to_string())?;
    payload::write_setup(&stub, &dir, &packing, &out, level.min(9)).map_err(|e| e.to_string())?;
    let size = std::fs::metadata(&out).map_err(|e| e.to_string())?.len();
    println!(
        "{}: {} files ({} bytes) in {size} bytes, version {}",
        out.display(),
        packing.entries.len(),
        packing.total_size(),
        packing.version
    );
    Ok(())
}

fn verify(args: &[String]) -> Result<(), String> {
    let [setup] = args else {
        return Err("usage: framecut-pack verify <setup.exe>".into());
    };
    let payload = Payload::open(setup.as_ref())
        .map_err(|e| e.to_string())?
        .ok_or("no program files in it")?;
    payload.verify().map_err(|e| e.to_string())?;
    for f in &payload.files {
        println!(
            "{}  {:>10}  {}",
            hex(&f.entry.sha256),
            f.entry.size,
            f.entry.path
        );
    }
    println!(
        "{setup}: version {}, {} files, all intact",
        payload.version,
        payload.files.len()
    );
    Ok(())
}

fn rust_notices(args: &[String]) -> Result<(), String> {
    let a = Args::parse(args, &["out", "manifest-path", "target", "root"])?;
    let out = PathBuf::from(a.require("out")?);
    let target = a.get("target").unwrap_or("x86_64-pc-windows-msvc");
    let mut roots = a.all("root");
    if roots.is_empty() {
        roots = vec!["fc-app", "fc-installer"];
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    // --locked: never rewrite Cargo.lock (it is shared); a stale lock fails here instead.
    cmd.args([
        "metadata",
        "--format-version",
        "1",
        "--locked",
        "--filter-platform",
        target,
    ]);
    if let Some(path) = a.get("manifest-path") {
        cmd.args(["--manifest-path", path]);
    }
    let output = cmd.output().map_err(|e| format!("cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let text = notices::rust_crates(&String::from_utf8_lossy(&output.stdout), &roots)
        .map_err(|e| e.to_string())?;
    std::fs::write(&out, text).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{}: notices for the crates {} link",
        out.display(),
        roots.join(", ")
    );
    Ok(())
}
