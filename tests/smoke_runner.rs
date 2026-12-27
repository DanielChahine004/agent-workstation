//! The page smoke runner (`compat/page/run_smoke.sh`): how many scripts run at once, and that a killed script is named FAILED.
//! A stand-in takes the place of the Python with playwright, so no browser and no server runs.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

/// The stand-in interpreter: notes how many runs are alive, then ends as told (cleanly, killed itself, or its parent shell killed).
const FAKE: &str = r#"#!/bin/sh
mkdir "$FAKE_DIR/run.$$"
ls -d "$FAKE_DIR"/run.* | wc -l >> "$FAKE_DIR/seen"
sleep 1
rmdir "$FAKE_DIR/run.$$"
case "$*" in
  *oncmd_smoke.py*) kill -9 $$ ;;
  *tree_smoke.py*) kill -9 $PPID ;;
esac
"#;

#[test]
fn the_page_runner_caps_scripts_at_once_and_names_a_killed_one_as_failed() {
    let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/page/run_smoke.sh");
    // the count of scripts, from the runner's own list
    let steps = std::fs::read_to_string(&runner).unwrap().lines().filter(|l| l.starts_with("step \"")).count();
    let dir = std::env::temp_dir().join(format!("smoke_runner_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("python");
    job::core::exe::write_exe(&fake, FAKE, 0o755).unwrap();

    let run = |cap: &str| Command::new("sh").arg(&runner).arg("/bin/true").env("PAGE_TEST_PYTHON", &fake).env("FAKE_DIR", &dir).env("TMPDIR", &dir).env("SMOKE_JOBS", cap).env_remove("SMOKE_SERIAL").output().unwrap();
    let out = run("3");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let seen: Vec<usize> = std::fs::read_to_string(dir.join("seen")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    let most = seen.iter().max().copied();
    let bad = run("none");
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(seen.len(), steps, "every script ran:\n{text}");
    assert_eq!(most, Some(3), "scripts alive at once: {seen:?}");
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("FAILED (exit 137)"), "the killed script:\n{text}");
    assert!(text.contains("FAILED (killed: no exit code)"), "the script whose shell was killed:\n{text}");
    let last = text.lines().last().unwrap_or("");
    assert!(last.starts_with(&format!("run_smoke: {steps} scripts run, 2 FAILED (")), "last line: {last}");
    assert!(last.contains("an --on job") && last.contains("the decision tree") && last.contains(", wall "), "last line: {last}");
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("SMOKE_JOBS"), "a cap that is no number is refused");
}
