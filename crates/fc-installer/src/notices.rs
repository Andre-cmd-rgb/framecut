//! License notices of the Rust crates compiled into the shipped executables, from
//! `cargo metadata` (no other tool needed). MIT, BSD and Apache licenses ask binary
//! distributions to carry their copyright and license text; this collects it into one file
//! (`licenses\RUST-CRATES.txt`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde_json::Value;

/// License texts larger than this are named but not copied (none of ours come close).
const MAX_TEXT: u64 = 256 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("cargo metadata: {0}")]
pub struct Error(String);

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Package {
    name: String,
    version: String,
    license: String,
    source: String,
    authors: Vec<String>,
    dir: String,
    license_file: Option<String>,
}

/// The third-party packages the workspace packages `roots` link (normal dependencies only,
/// as resolved for the platform `cargo metadata --filter-platform` was given), with their
/// license texts. `metadata` is the JSON `cargo metadata --format-version 1` prints.
pub fn rust_crates(metadata: &str, roots: &[&str]) -> Result<String, Error> {
    let meta: Value = serde_json::from_str(metadata).map_err(|e| Error(e.to_string()))?;
    let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let packages: HashMap<String, &Value> = meta["packages"]
        .as_array()
        .ok_or_else(|| Error("no packages".into()))?
        .iter()
        .filter_map(|p| Some((str_of(p, "id")?, p)))
        .collect();
    let members: HashSet<&str> = meta["workspace_members"]
        .as_array()
        .ok_or_else(|| Error("no workspace_members".into()))?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let nodes: HashMap<&str, &Value> = meta["resolve"]["nodes"]
        .as_array()
        .ok_or_else(|| Error("no resolve graph (don't pass --no-deps)".into()))?
        .iter()
        .filter_map(|n| Some((n["id"].as_str()?, n)))
        .collect();

    let mut queue: VecDeque<&str> = VecDeque::new();
    for root in roots {
        let id = members
            .iter()
            .find(|id| packages.get(**id).and_then(|p| p["name"].as_str()) == Some(*root))
            .ok_or_else(|| Error(format!("{root} isn't a workspace package")))?;
        queue.push_back(*id);
    }
    let mut seen: HashSet<&str> = queue.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        let Some(node) = nodes.get(id) else { continue };
        for dep in node["deps"].as_array().into_iter().flatten() {
            let normal = dep["dep_kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|k| k["kind"].is_null()));
            if let (true, Some(pkg)) = (normal, dep["pkg"].as_str())
                && seen.insert(pkg)
            {
                queue.push_back(pkg);
            }
        }
    }

    let mut list: Vec<Package> = seen
        .iter()
        .filter(|id| !members.contains(**id))
        .filter_map(|id| packages.get(*id).copied())
        .map(|p| {
            let manifest = str_of(p, "manifest_path").unwrap_or_default();
            Package {
                name: str_of(p, "name").unwrap_or_default(),
                version: str_of(p, "version").unwrap_or_default(),
                license: str_of(p, "license").unwrap_or_else(|| "(see license file)".into()),
                source: str_of(p, "repository").unwrap_or_else(|| "https://crates.io".into()),
                authors: p["authors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect(),
                dir: Path::new(&manifest)
                    .parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default(),
                license_file: str_of(p, "license_file"),
            }
        })
        .collect();
    list.sort();

    let mut licenses: BTreeMap<&str, usize> = BTreeMap::new();
    for p in &list {
        *licenses.entry(p.license.as_str()).or_default() += 1;
    }
    let mut out = String::new();
    let _ = write!(
        out,
        "Rust crates compiled into Framecut\r\n\
         ==================================\r\n\r\n\
         Framecut's executables include the following {} open-source Rust crates. Each is\r\n\
         listed with its license and the license and notice files it ships.\r\n\r\nLicenses:\r\n",
        list.len()
    );
    for (license, count) in &licenses {
        let _ = writeln!(out, "  {count:>4}  {license}\r");
    }
    for p in &list {
        let _ = write!(
            out,
            "\r\n{}\r\n{} {}\r\nLicense: {}\r\nSource: {}\r\n{}\r\n",
            "=".repeat(78),
            p.name,
            p.version,
            p.license,
            p.source,
            "-".repeat(78)
        );
        let texts = license_texts(p);
        if texts.is_empty() {
            out.push_str(
                "(The package ships no license file; the license named above applies.)\r\n",
            );
            let authors = if p.authors.is_empty() {
                format!("the {} authors", p.name)
            } else {
                p.authors.join(", ")
            };
            let _ = write!(out, "Copyright (c) {authors}\r\n");
            // MIT asks for its text with every copy. Apache-2.0's is in this file many times.
            if p.license.split([' ', '/', '(', ')']).any(|id| id == "MIT") {
                let _ = write!(out, "\r\n{}", MIT_TEXT.replace('\n', "\r\n"));
            }
        }
        for (name, text) in texts {
            let _ = write!(out, "\r\n[{name}]\r\n\r\n");
            for line in text.lines() {
                out.push_str(line.trim_end());
                out.push_str("\r\n");
            }
        }
    }
    Ok(out)
}

/// The MIT license after its copyright line, for packages that name it but ship no file.
const MIT_TEXT: &str = "\
Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the \"Software\"), to deal in the Software without
restriction, including without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
";

/// The package's license and notice files, by name. One that can't be copied is still named,
/// with the reason in place of its text.
fn license_texts(p: &Package) -> Vec<(String, String)> {
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(items) = fs::read_dir(&p.dir) {
        for item in items.flatten() {
            let name = item.file_name().to_string_lossy().to_ascii_uppercase();
            let is_text = [
                "LICENSE",
                "LICENCE",
                "COPYING",
                "NOTICE",
                "COPYRIGHT",
                "UNLICENSE",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix));
            if is_text && item.file_type().is_ok_and(|t| t.is_file()) {
                files.push(item.path());
            }
        }
    }
    if let Some(extra) = &p.license_file {
        let extra = Path::new(&p.dir).join(extra);
        if !files.iter().any(|f| f == &extra) {
            files.push(extra);
        }
    }
    files.sort();
    files
        .into_iter()
        .map(|f| {
            let name = f.file_name().unwrap_or(f.as_os_str()).to_string_lossy();
            let text = match fs::metadata(&f) {
                Ok(m) if m.len() > MAX_TEXT => {
                    format!("({} bytes, not copied; see the source above)", m.len())
                }
                Ok(_) => match fs::read(&f) {
                    Ok(text) => String::from_utf8_lossy(&text).into_owned(),
                    Err(e) => format!("(can't be read: {e}; see the source above)"),
                },
                Err(e) => format!("(can't be read: {e}; see the source above)"),
            };
            (name.into_owned(), text)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_normal_dependencies_only() {
        let dir = crate::test_dir("notices");
        let mk = |name: &str| {
            let d = dir.join(name);
            fs::create_dir_all(&d).unwrap();
            d.join("Cargo.toml")
                .display()
                .to_string()
                .replace('\\', "\\\\")
        };
        let (app, lib, build, test, inner) =
            (mk("app"), mk("lib"), mk("build"), mk("test"), mk("inner"));
        fs::write(
            dir.join("lib").join("LICENSE-MIT"),
            "Copyright lib authors\nMIT text",
        )
        .unwrap();
        fs::write(dir.join("lib").join("NOTICE-BIG"), vec![b'x'; 300_000]).unwrap();
        let meta = format!(
            r#"{{
            "packages": [
              {{"id": "app", "name": "fc-app", "version": "0.1.0", "license": null, "manifest_path": "{app}"}},
              {{"id": "lib", "name": "lib", "version": "1.0.0", "license": "MIT", "manifest_path": "{lib}"}},
              {{"id": "build", "name": "build", "version": "1.0.0", "license": "MIT", "manifest_path": "{build}"}},
              {{"id": "test", "name": "test", "version": "1.0.0", "license": "MIT", "manifest_path": "{test}"}},
              {{"id": "inner", "name": "inner", "version": "2.0.0", "license": "MIT/Apache-2.0", "authors": ["A. Writer <a@example.org>", "B"], "manifest_path": "{inner}"}}
            ],
            "workspace_members": ["app"],
            "resolve": {{"nodes": [
              {{"id": "app", "deps": [
                {{"pkg": "lib", "dep_kinds": [{{"kind": null, "target": null}}]}},
                {{"pkg": "build", "dep_kinds": [{{"kind": "build", "target": null}}]}},
                {{"pkg": "test", "dep_kinds": [{{"kind": "dev", "target": null}}]}}
              ]}},
              {{"id": "lib", "deps": [{{"pkg": "inner", "dep_kinds": [{{"kind": null, "target": null}}]}}]}},
              {{"id": "build", "deps": []}}, {{"id": "test", "deps": []}}, {{"id": "inner", "deps": []}}
            ]}}
          }}"#
        );
        let text = rust_crates(&meta, &["fc-app"]).unwrap();
        assert!(
            text.contains("include the following 2 open-source"),
            "{text}"
        );
        assert!(text.contains("lib 1.0.0\r\nLicense: MIT"));
        assert!(text.contains("inner 2.0.0\r\nLicense: MIT/Apache-2.0"));
        assert!(text.contains("[LICENSE-MIT]\r\n\r\nCopyright lib authors\r\nMIT text\r\n"));
        // No license file: who wrote it and the text MIT asks for.
        assert!(text.contains("ships no license file"));
        assert!(text.contains(
            "Copyright (c) A. Writer <a@example.org>, B\r\n\r\nPermission is hereby granted"
        ));
        assert_eq!(text.matches("Permission is hereby granted").count(), 1);
        // Too large to copy: named, with the reason.
        assert!(text.contains("[NOTICE-BIG]\r\n\r\n(300000 bytes, not copied"));
        assert!(!text.contains("build 1.0.0") && !text.contains("test 1.0.0"));
        assert!(rust_crates(&meta, &["missing"]).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
