//! `launch`: start a job's unit and wait until its runner has taken over (job.py:13362).

use super::backend::{Backend, LaunchError};
use super::control::mark_lost;
use crate::core::record::JobRecord;
use crate::core::state::{remove_file, State};
use crate::core::when;
use std::time::Duration;

/// `jobs-<project>.slice`, with every character outside `[A-Za-z0-9_]` replaced by `_`.
pub fn slice_for(project: &str) -> String {
    let p: String = project.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    format!("jobs-{p}.slice")
}

/// How long to wait for the runner to leave `starting`: `TRIES` looks, `POLL` apart.
pub const TRIES: u32 = 50;
pub const POLL: Duration = Duration::from_millis(100);

/// Start the job's unit and wait until its runner has taken over. A failed start (any cause) marks the record `failed` with the
/// cause as its note and removes the environment file; a runner that never took over marks it `lost`. Both return the error.
pub fn launch(state: &State, be: &dyn Backend, rec: &JobRecord) -> Result<(), LaunchError> {
    let id = rec.id();
    if let Err(e) = be.launch(rec) {
        // Whatever stopped the start (systemd-run refused or timed out, a record key is missing), the record says so and the
        // job does not sit as `starting` until the reconciler marks it lost for the wrong reason.
        let note = e.to_string();
        state.update_job(id, |r| {
            r.set("state", "failed");
            r.set("ended", when::now());
            r.set("note", note);
        })?;
        remove_file(&state.env_path(id))?;
        return Err(e);
    }
    // systemd-run returns before the unit has really started; make sure it did.
    for _ in 0..TRIES {
        if state.read_job(id)?.state() != "starting" {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
    if !be.is_active(id)? {
        let (cause, hint) = (be.start_failure(rec), be.start_failure_hint(id));
        mark_lost(state, id, Some(&format!("failed to start: {cause}; see: {hint}")), None, false)?;
        return Err(LaunchError::NotTaken(format!("{id} failed to start: {cause} ({hint})")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_failed_start_marks_the_record_failed_with_its_cause() {
        // Review finding: an error other than a refusal left the record `starting`, later marked lost with a wrong cause.
        use crate::core::state::State;
        use crate::core::testutil::scratch;
        let st = State::new(scratch("launch_other"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-aa01";
        let mut rec = JobRecord::parse(&format!(r#"{{"id":"{id}","state":"starting","submitted":1.0}}"#)).unwrap();
        st.write_job(&st.lock_db().unwrap(), &mut rec).unwrap();
        st.write_env(id, &serde_json::Map::new()).unwrap();
        let be = crate::run::fake::Fake::new();
        be.launch_other.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = launch(&st, &be, &rec).unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
        let r = st.read_job(id).unwrap();
        assert_eq!((r.state(), r.str("note")), ("failed", Some("systemd-run timed out after 30 s")));
        assert!(!st.env_path(id).exists());
    }

    #[test]
    fn slice_names() {
        assert_eq!(slice_for("alpha_main"), "jobs-alpha_main.slice");
        assert_eq!(slice_for("my-proj.x"), "jobs-my_proj_x.slice");
    }
}
