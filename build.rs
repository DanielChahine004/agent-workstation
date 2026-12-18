//! Embeds the dashboard's page files (design section 6): `web/index.html`, `web/map.js`, `web/sw.js` and `web/fonts/*.woff2`, from `web/` or
//! from the folder `$JOB_WEB_DIR` names. The table goes to `$OUT_DIR/web_files.rs`. A missing required file stops the build.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    // The commit a build from source is made from (the Versions page shows it). A release build carries JOB_RELEASE_TAG instead (release.yml).
    // No Git checkout leaves it unset and the page says the commit is unknown.
    println!("cargo:rerun-if-env-changed=JOB_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=JOB_RELEASE_TAG");
    println!("cargo:rerun-if-env-changed=JOB_RELEASE_REPO");
    if std::env::var_os("JOB_BUILD_COMMIT").is_none() {
        if let Ok(o) = std::process::Command::new("git").args(["rev-parse", "--short=7", "HEAD"]).output() {
            if o.status.success() {
                println!("cargo:rustc-env=JOB_BUILD_COMMIT={}", String::from_utf8_lossy(&o.stdout).trim());
            }
        }
        // the commit changes when HEAD moves (a checkout) and when the branch HEAD names moves (a commit, a rebase, a pack of refs)
        let git = |args: &[&str]| std::process::Command::new("git").args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let mut watch = vec![git(&["rev-parse", "--git-path", "HEAD"]), git(&["rev-parse", "--git-path", "packed-refs"])];
        if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
            watch.push(git(&["rev-parse", "--git-path", &r]));
        }
        for w in watch.into_iter().flatten() {
            println!("cargo:rerun-if-changed={w}");
        }
    }
    println!("cargo:rerun-if-env-changed=JOB_WEB_DIR");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let dir = std::env::var("JOB_WEB_DIR").map(PathBuf::from).unwrap_or_else(|_| manifest.join("web"));
    println!("cargo:rerun-if-changed={}", dir.display());
    for need in ["index.html", "map.js", "sw.js"] {
        if !dir.join(need).is_file() {
            panic!("build: the page file {} is missing; the web module embeds it (copy the page into web/, or set JOB_WEB_DIR)", dir.join(need).display());
        }
    }
    let mut names: Vec<String> = vec!["index.html".into(), "map.js".into(), "sw.js".into()];
    let fonts = dir.join("fonts");
    let mut found: Vec<String> = std::fs::read_dir(&fonts)
        .unwrap_or_else(|e| panic!("build: cannot list {}: {e}", fonts.display()))
        .map(|e| e.expect("directory entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".woff2"))
        .map(|n| format!("fonts/{n}"))
        .collect();
    found.sort();
    if found.is_empty() {
        panic!("build: no .woff2 file in {}", fonts.display());
    }
    names.extend(found);
    let mut out = String::from("pub const FILES: &[(&str, &[u8])] = &[\n");
    for n in &names {
        println!("cargo:rerun-if-changed={}", dir.join(n).display());
        writeln!(out, "    ({n:?}, include_bytes!({:?})),", abs(&dir.join(n))).expect("write to String");
    }
    out.push_str("];\n");
    let dest = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("web_files.rs");
    std::fs::write(&dest, out).unwrap_or_else(|e| panic!("build: cannot write {}: {e}", dest.display()));
}

fn abs(p: &Path) -> String {
    p.canonicalize().unwrap_or_else(|e| panic!("build: cannot resolve {}: {e}", p.display())).display().to_string()
}
