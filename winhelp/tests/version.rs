//! The helper ships with `job` and their versions switch together: its version must be the `job` crate's (../Cargo.toml).

fn package_version(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_package = l == "[package]";
        } else if in_package {
            if let Some(v) = l.strip_prefix("version").map(str::trim_start).and_then(|r| r.strip_prefix('=')) {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

#[test]
fn same_version_as_job() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml");
    let text = std::fs::read_to_string(root).expect("the job crate's Cargo.toml is one folder up");
    let job = package_version(&text).expect("the job crate's [package] has a version");
    assert_eq!(job, env!("CARGO_PKG_VERSION"), "winhelp/Cargo.toml's version must be the job crate's ({job})");
}

#[test]
fn reads_only_the_package_version() {
    assert_eq!(package_version("[dependencies]\nversion = \"9\"\n[package]\nname = \"x\"\nversion = \"1.2.3\"\n").as_deref(), Some("1.2.3"));
    assert_eq!(package_version("[package]\nname = \"x\"\n"), None);
}
