//! The shadow write ban reaches the `Posix` back-end: no start, stop, freeze or thaw, and no file written. One test in its own
//! process: the flag is process-wide and cannot be cleared.

mod common;

use job::core::config::Config;
use job::core::record::JobRecord;
use job::core::state;
use job::core::Error;
use job::run::backend::{Backend, LaunchError};
use job::run::posix::Posix;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn posix_in_shadow_mode_starts_nothing_and_writes_nothing() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("posix-shadow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.display().to_string();
    let cfg = Config::parse(None, "t", &|n| match n {
        "HOME" => Some(std::env::var("HOME").unwrap()),
        "JOBS_STATE" => Some(state_dir.clone()),
        _ => None,
    })
    .unwrap();
    let be = Posix::new(cfg, dir.join("config.toml"), PathBuf::from(common::job_path()), "jobrs-test-");
    let rec = JobRecord::parse(&format!(r#"{{"id":"0101-000000-0001","state":"starting","name":"x","project":"p","cwd":"{state_dir}","nice":10}}"#)).unwrap();

    state::set_shadow();
    let shadow = |what: &str, r: Result<(), Error>| assert!(matches!(r, Err(Error::Shadow { .. })), "{what}: {r:?}");
    match be.launch(&rec) {
        Err(LaunchError::Other(Error::Shadow { .. })) => {}
        r => panic!("launch in shadow mode: {r:?}"),
    }
    shadow("stop", be.stop("0101-000000-0001", Duration::from_secs(1)));
    shadow("freeze", be.freeze("0101-000000-0001"));
    shadow("thaw", be.thaw("0101-000000-0001"));
    assert!(!dir.join("posix").exists(), "no pid folder was made");
    // reads still work
    assert!(be.live().unwrap().is_empty());
}
