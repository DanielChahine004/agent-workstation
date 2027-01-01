//! Admission against the jobs cap: what running and paused jobs may still take and what they hold both count.
//! Every expected verdict is the sum written beside it: over running and long-paused jobs max(held, min(reservation,
//! 1.5 x peak)) (the whole reservation where no peak is recorded), plus the new job's need, against the 12 GB cap.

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
    // a paused job here reserved what it holds
    let old = running.iter().map(|&(r, h)| ("running", Some(r), h)).chain(paused.iter().map(|&h| ("paused", Some(h), h)));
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
    assert!(w.contains("5.0 GB reserved by running or paused jobs and not held yet"), "{w}");
}

#[test]
fn a_job_that_fits_beside_both_starts() {
    // max(3, 1) running + 1.5 paused + 6 = 10.5 <= 12
    assert_eq!(admit("memadmit_fits", &[(30, 10)], &[15], "6G", true), None);
    // the running job outgrew its reservation of 1: 1.25 x the 3 it holds = 3.75; + 3 paused + 5.25 = 12 <= 12
    assert_eq!(admit("memadmit_edge", &[(10, 30)], &[30], "5376M", true), None);
    assert!(admit("memadmit_edge_over", &[(10, 30)], &[30], "5478M", true).is_some());
}

/// An aged job of `state` that reserved `reserve` tenths of a GB, holds `held` and has held `peak` at most (None: its record
/// has no figure). The fake's cgroup is set to `held`.
fn aged(be: &Fake, id: &str, state: &str, reserve: u64, held: u64, peak: Option<u64>) -> JobRecord {
    let cg = format!("/cg/{id}");
    let mut v = json!({"id": id, "state": state, "started": 1.0, "submitted": 1.0, "cgroup": cg, "cmd": "x", "cwd": "/w", "mem_reserve": tenths(reserve)});
    if let Some(p) = peak {
        v["held_peak"] = json!(tenths(p));
    }
    be.cg_held.lock().unwrap().insert(cg, tenths(held));
    JobRecord::from_value(v).unwrap()
}

/// What admission keeps for the job beyond the `held` tenths it holds.
fn kept_for(j: &JobRecord, held: u64) -> u64 {
    super::memcheck::kept(std::slice::from_ref(j), "", 1000.0, &|_| Some(tenths(held))).of_cap().0
}

#[test]
fn an_aged_job_is_kept_at_one_and_a_half_times_its_peak_and_never_above_its_reservation() {
    let be = Fake::new();
    // reserved 8.0, holds 2.5, peak 2.8: kept at 1.5 x 2.8 = 4.2 in all, not 8.0 and not nothing
    let kept = kept_for(&aged(&be, "a", "running", 80, 25, Some(28)), 25);
    assert!((kept + tenths(25)).abs_diff(tenths(42)) < 8, "{kept}");
    // holds 5 at a peak of 5 with 6 reserved: 1.5 x 5 is above the reservation, so 6
    let kept = kept_for(&aged(&be, "b", "running", 60, 50, Some(50)), 50);
    assert!((kept + tenths(50)).abs_diff(tenths(60)) < 8, "{kept}");
    // it outgrew 1.5 x its recorded peak before the guard wrote it: what it holds counts
    assert_eq!(kept_for(&aged(&be, "c", "running", 80, 30, Some(10)), 30), 0);
    // no peak on the record: the whole reservation, a counted fallback
    let before = crate::core::fallback::own::count();
    assert_eq!(kept_for(&aged(&be, "d-nopeak", "running", 80, 25, None), 25), tenths(80) - tenths(25));
    assert!(crate::core::fallback::own::count() > before);
}

/// The waiting line of a new job with `--mem need` beside `jobs` (None: admitted), and its decision-log line.
fn admit_beside(name: &str, be: &Fake, jobs: Vec<JobRecord>, used: u64, need: &str) -> (Option<String>, serde_json::Value) {
    let dir = scratch(name);
    let st = State::new(&dir);
    st.ensure_dirs().unwrap();
    for mut j in jobs {
        st.write_job(&st.lock_db().unwrap(), &mut j).unwrap();
    }
    be.set_used(tenths(used));
    let mut me = JobRecord::from_value(json!({"id": "1217-100009-ff09", "state": "starting", "submitted": 2.0, "cmd": "y", "cwd": "/w", "mem_limit": need, "queue": true})).unwrap();
    st.write_job(&st.lock_db().unwrap(), &mut me).unwrap();
    let probe = Probe(Default::default(), Default::default(), Default::default(), Default::default());
    let stop_once_waiting = || st.read_job(me.id()).unwrap().str("mem_wait").is_some();
    let got = wait_for_memory(&st, be, &probe, me.id(), &me, true, SizeRule::Today, &stop_once_waiting, Duration::from_millis(1), Default::default()).unwrap();
    let log = std::fs::read_to_string(dir.join(crate::run::memlog::FILE)).unwrap();
    let line = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    (got.is_none().then(|| st.read_job(me.id()).unwrap().str("mem_wait").expect("a waiting line").to_string()), line)
}

#[test]
fn a_long_paused_job_keeps_its_figure_so_its_room_is_not_given_away() {
    // P reserved 8, holds 2 paused, peak 4: kept at 6; 6 + 7 = 13 > 12, though 2 + 7 = 9 are held
    let be = Fake::new();
    let p = aged(&be, "1217-100000-aa00", "paused", 80, 20, Some(40));
    let (w, _) = admit_beside("memadmit_paused_keeps", &be, vec![p], 20, "7G");
    let w = w.expect("the paused job's room is not free");
    assert!(w.contains("4.0 GB reserved by running or paused jobs and not held yet"), "{w}");
}

/// The reviewer's case: R reserves 8 and holds 2 running, P reserves 6 and holds 3 paused, each at its peak so far.
fn reviewers_jobs(be: &Fake) -> Vec<JobRecord> {
    vec![aged(be, "1217-100000-aa00", "running", 80, 20, Some(20)), aged(be, "1217-100001-aa01", "paused", 60, 30, Some(30))]
}

#[test]
fn with_r_kept_at_3_and_paused_p_at_4_5_a_job_of_4_5_starts_and_one_of_4_6_waits() {
    // 3 + 4.5 + 4.5 = 12 <= 12
    let be = Fake::new();
    let (w, line) = admit_beside("memadmit_reviewer_fits", &be, reviewers_jobs(&be), 50, "4608M");
    assert_eq!(w, None);
    // the log says what was counted and the peak it came from
    let jobs: Vec<_> = line["jobs"].as_array().unwrap().iter().map(|j| (j["counted"].as_u64().unwrap(), j["peak"].as_u64())).collect();
    assert_eq!(jobs, [(tenths(20) * 3 / 2 - tenths(20), Some(tenths(20))), (tenths(30) * 3 / 2 - tenths(30), Some(tenths(30)))], "{line}");
    let be = Fake::new();
    assert!(admit_beside("memadmit_reviewer_waits", &be, reviewers_jobs(&be), 50, "4700M").0.is_some());
}

#[test]
fn an_unreadable_paused_job_leaves_the_phrase_out_and_does_not_fail_the_reading() {
    let be = Fake::new();
    let p = aged(&be, "1217-100000-aa00", "paused", 60, 30, Some(30));
    be.unreadable.lock().unwrap().insert("/cg/1217-100000-aa00".into());
    be.set_used(tenths(30));
    let before = crate::core::fallback::own::count();
    let r = super::memcheck::reading(&be, &[p]).expect("a reading: paused_held only words a waiting line");
    assert_eq!(r.paused_held.0, 0);
    assert!(crate::core::fallback::own::count() > before);
}

/// A record of a job paused by hand before its command started, with `--mem 8G`; `admitted`: it was let past the wait.
fn paused_unstarted(admitted: bool) -> JobRecord {
    let mut v = json!({"id": "1217-100000-aa00", "state": "paused", "submitted": 1.0, "cgroup": "/cg/w", "cmd": "x", "cwd": "/w", "mem_limit": "8G"});
    if admitted {
        v["mem_admitted"] = json!(2.0);
        v["mem_claim"] = json!(tenths(30));
    }
    JobRecord::from_value(v).unwrap()
}

#[test]
fn a_job_paused_while_it_still_waits_keeps_nothing() {
    assert_eq!(kept_for(&paused_unstarted(false), 0), 0);
}

#[test]
fn a_job_paused_after_it_was_let_past_keeps_what_it_was_admitted_at() {
    // long after the claim's 120 s: still the 3 it was let past with, not its --mem of 8
    assert_eq!(kept_for(&paused_unstarted(true), 0), tenths(30));
}

#[test]
fn what_a_paused_job_has_in_swap_is_kept_for_its_return() {
    let be = Fake::new();
    // reserved 4, peak 1, holds 0.5 with 2.5 more in swap: the 2.5 come back, though 1.5 x the peak is only 1.5
    let mut j = aged(&be, "a", "paused", 40, 5, Some(10));
    j.set("mem_swapped", tenths(25));
    assert_eq!(kept_for(&j, 5), tenths(25));
}

#[test]
fn a_job_holding_more_than_it_reserved_is_kept_at_a_quarter_above_what_it_holds_up_to_its_mem() {
    let be = Fake::new();
    // reserved 2, holds 3: it may grow to 3.75, so 0.75 is kept beyond what it holds
    let mut j = aged(&be, "a-out", "running", 20, 30, Some(30));
    assert!(kept_for(&j, 30).abs_diff(tenths(30) / 4) < 8, "{}", kept_for(&j, 30));
    // not past its --mem
    j.set("mem_limit", "3277M");
    assert_eq!(kept_for(&j, 30), (3277u64 << 20) - tenths(30));
    // the same just after its start
    j.set("mem_limit", "8G");
    j.set("started", 990.0);
    assert!(kept_for(&j, 30).abs_diff(tenths(30) / 4) < 8, "{}", kept_for(&j, 30));
}
