//! Embeds a build identifier, read locally (never from the network).
//!
//! `FRAMECUT_BUILD_ID`, when set, wins (packaging can pass a tag or CI run). Otherwise release
//! builds embed the short git commit and rebuild when HEAD moves; debug builds embed `dev` so
//! that commits by others don't recompile this crate and everything that depends on it.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FRAMECUT_BUILD_ID");
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let id = match std::env::var("FRAMECUT_BUILD_ID") {
        Ok(id) if !id.trim().is_empty() => clean(&id),
        _ if profile == "release" => git_commit().unwrap_or_else(|| "unknown".to_owned()),
        _ => "dev".to_owned(),
    };
    println!("cargo:rustc-env=FC_DIAG_BUILD_ID={id}");
    println!("cargo:rustc-env=FC_DIAG_BUILD_PROFILE={profile}");
}

/// Keeps only characters that are safe in a log line and an env value.
fn clean(id: &str) -> String {
    id.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-+".contains(*c))
        .take(64)
        .collect()
}

fn git(args: &[&str]) -> Option<String> {
    let dir = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

fn watch(git_path: &str) {
    if let Some(p) = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        git_path,
    ]) && Path::new(&p).exists()
    {
        println!("cargo:rerun-if-changed={p}");
    }
}

fn git_commit() -> Option<String> {
    let commit = clean(&git(&["rev-parse", "--short=12", "HEAD"])?);
    watch("HEAD");
    watch("packed-refs");
    if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(&r);
    }
    Some(commit)
}
