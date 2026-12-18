//! Test helpers: scratch folders under the crate's `target/`, never the live state.

use std::path::PathBuf;

/// A new empty folder `target/test-scratch/<name>-<pid>`.
pub fn scratch(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch").join(format!("{name}-{}", std::process::id()));
    // fallback: test helper: the folder may not exist yet
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("create scratch folder");
    d
}
