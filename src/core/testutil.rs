//! Test helpers: scratch folders under the crate's `target/`, never the live state.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A new empty folder `target/test-scratch/<name>-<pid>-<n>`, this call's own: two tests that pick one name do not share it.
pub fn scratch(name: &str) -> PathBuf {
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch").join(format!("{name}-{}-{n}", std::process::id()));
    // fallback: test helper: the folder may not exist yet
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("create scratch folder");
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_tests_that_pick_one_name_get_a_folder_each() {
        let a = scratch("same-name");
        std::fs::write(a.join("mine"), "").unwrap();
        let b = scratch("same-name");
        assert_ne!(a, b);
        assert!(a.join("mine").exists(), "the second call left the first folder alone");
    }
}
