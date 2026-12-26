//! Review B4: the release builds the helper only after its tests (version.rs among them) pass in the same job.

#[test]
fn the_release_tests_the_helper_before_building_it() {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows/release.yml");
    let t = std::fs::read_to_string(p).unwrap().replace("\r\n", "\n"); // a Windows checkout may give CRLF (review 2, R1)
    let job = &t[t.find("\n  windows:\n").expect("a windows job")..];
    let job = &job[..job[1..].find("\n  publish:").expect("the publish job follows") + 1];
    let test = job.find("cargo test --locked").expect("the windows job runs the helper's tests");
    let build = job.find("cargo build --release --locked").expect("the windows job builds the helper");
    assert!(test < build, "tests first");
    assert!(!job[..build].contains("continue-on-error"), "a failed test stops the build");
}
