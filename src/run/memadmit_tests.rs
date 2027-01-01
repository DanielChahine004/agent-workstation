//! Admission against the jobs cap: what running jobs may still take and what paused jobs hold both count.
//! Every expected verdict is the sum written beside it: over running jobs max(reservation, held), plus what paused jobs
//! hold, plus the new job's need, against the 12 GB cap.

use super::fake::{Fake, Probe};
use super::memcheck::{wait_for_memory, SizeRule};
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::testutil::scratch;
use serde_json::json;
use std::time::Duration;

/// Tenths of a GB, in bytes.
fn tenths(n: u64) -> u64 {
    n * (1u64 << 30) / 10
}

/// The waiting line of a new job with `--mem need` beside `running` `(reservation, held)` and `paused` `(held)` jobs,
/// all started long ago; None: it was admitted.
fn admit(name: &str, running: &[(u64, u64)], paused: &[u64], need: &str, backfill: bool) -> Option<String> {
    let st = State::new(scratch(name));
    st.ensure_dirs().unwrap();
    let be = Fake::new(); // cap 12 GB, 64 GB free on the machine
    let mut used = 0;
    let old = running.iter().map(|&(r, h)| ("running", Some(r), h)).chain(paused.iter().map(|&h| ("paused", None, h)));
    for (i, (state, reserve, held)) in old.enumerate() {
        let cg = format!("/cg/{i}");
        let mut v = json!({"id": format!("1217-10000{i}-aa0{i}"), "state": state, "started": 1.0, "submitted": 1.0, "cgroup": cg, "cmd": "x", "cwd": "/w"});
        if let Some(r) = reserve {
            v["mem_reserve"] = json!(tenths(r));
        }
        st.write_job(&st.lock_db().unwrap(), &mut JobRecord::from_value(v).unwrap()).unwrap();
        used += tenths(held);
        be.cg_held.lock().unwrap().insert(cg, tenths(held));
    }
    be.set_used(used);
    let mut me = JobRecord::from_value(json!({"id": "1217-100009-ff09", "state": "starting", "submitted": 2.0, "cmd": "y", "cwd": "/w", "mem_limit": need, "queue": true})).unwrap();
    st.write_job(&st.lock_db().unwrap(), &mut me).unwrap();
    let probe = Probe(Default::default(), Default::default(), Default::default(), Default::default());
    // stop as soon as the job is made to wait
    let stop_once_waiting = || st.read_job(me.id()).unwrap().str("mem_wait").is_some();
    let got = wait_for_memory(&st, &be, &probe, me.id(), &me, backfill, SizeRule::Today, &stop_once_waiting, Duration::from_millis(1), Default::default()).unwrap();
    match got {
        Some(_) => None,
        None => Some(st.read_job(me.id()).unwrap().str("mem_wait").expect("a waiting line").to_string()),
    }
}

#[test]
fn the_line_names_what_paused_jobs_hold() {
    // 2.6 running + (3.3 + 2.7 + 1.5) paused = 10.1 GB held; with 6 more: 16.1 > 12
    for backfill in [true, false] {
        let w = admit("memadmit_paused", &[(26, 26)], &[33, 27, 15], "6G", backfill).expect("16.1 GB do not fit under 12");
        assert!(w.contains("jobs hold 10.1 GB of their 12.0 GB cap, 7.5 GB of it held by paused jobs"), "{w}");
    }
}

#[test]
fn a_running_jobs_reservation_is_kept_for_as_long_as_it_runs() {
    // max(5.5, 0.5) running + (3.3 + 2.7) paused + 1 = 12.5 > 12, though only 6.5 GB are held now
    let w = admit("memadmit_aged", &[(55, 5)], &[33, 27], "1G", true).expect("12.5 GB do not fit under 12");
    assert!(w.contains("5.0 GB reserved by running jobs and not held yet"), "{w}");
}

#[test]
fn a_job_that_fits_beside_both_starts() {
    // max(3, 1) running + 1.5 paused + 6 = 10.5 <= 12
    assert_eq!(admit("memadmit_fits", &[(30, 10)], &[15], "6G", true), None);
    // max(1, 3) running (it outgrew its reservation: what it holds counts) + 3 paused + 6 = 12 <= 12
    assert_eq!(admit("memadmit_edge", &[(10, 30)], &[30], "6G", true), None);
}
