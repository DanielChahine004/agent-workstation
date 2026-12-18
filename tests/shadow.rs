//! The shadow write ban. One test in its own process: the flag is process-wide and cannot be cleared.

use job::core::record::JobRecord;
use job::core::state::{self, FileLock, Mode, State};
use job::core::{Error, Result};
use std::fs;
use std::path::PathBuf;

fn rec(id: &str) -> JobRecord {
    JobRecord::parse(&format!(r#"{{"id":"{id}","state":"done","submitted":1.0}}"#)).unwrap()
}

#[test]
fn shadow_refuses_every_writer_and_changes_nothing() {
    let dir: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("shadow-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let st = State::new(&dir);
    st.ensure_dirs().unwrap();
    let id = "0101-000000-0001";
    let g = st.lock_db().unwrap();
    st.write_job(&g, &mut rec(id)).unwrap();
    drop(g);
    let log = st.log_path(id);
    fs::write(&log, "a").unwrap();
    let before = fs::read_to_string(st.job_path(id)).unwrap();

    state::set_shadow();
    assert!(state::is_shadow());

    let shadow = |what: &str, r: Result<()>| assert!(matches!(r, Err(Error::Shadow { .. })), "{what}: {r:?}");
    shadow("write_atomic default", state::write_atomic(&dir.join("x"), b"x", Mode::Default));
    shadow("write_atomic secret", state::write_atomic(&dir.join("x"), b"x", Mode::Secret));
    shadow("append", state::append(&log, b"b"));
    shadow("open_append", state::open_append(&log).map(|_| ()));
    shadow("create_dir_all", state::create_dir_all(&dir.join("newdir")));
    shadow("remove_file", state::remove_file(&log).map(|_| ()));
    shadow("ensure_dirs", st.ensure_dirs());
    shadow("FileLock::acquire", FileLock::acquire(&st.db_lock_path()).map(|_| ()));
    shadow("FileLock::try_acquire", FileLock::try_acquire(&st.gpu_lock_path()).map(|_| ()));
    shadow("lock_db", st.lock_db().map(|_| ()));
    shadow("write_env", st.write_env(id, &serde_json::Map::new()));
    shadow("update_job", st.update_job(id, |r| r.set("state", "failed")).map(|_| ()));

    assert_eq!(fs::read_to_string(st.job_path(id)).unwrap(), before, "record changed");
    assert_eq!(fs::read_to_string(&log).unwrap(), "a", "log changed");
    assert!(!dir.join("x").exists() && !dir.join("newdir").exists());
    // reads still work
    assert_eq!(state::all_jobs(&st).unwrap().jobs.len(), 1);
}
