//! The job records a job's runner works with, read one file at a time. A runner lives as long as its job, and one that parses
//! every record holds tens of megabytes of freed heap for all that time; there are thousands of records and a few dozen live jobs.
//!
//! [`runner_jobs`] gives: every live record, every record naming processes that outlived SIGKILL, and for each live job (and `me`)
//! the past runs that size it (the last [`HISTORY_RUNS`] `done` ones of its command and of its name, the last of each ended any
//! way, the last [`NEED_RUNS`] of its exact command). `memcheck`'s sizing gives the same answer on this list as on all records. Between calls only a few numbers per record
//! are kept (its file's identity and hashes of what sizes runs), never its text.

use super::memcheck::{self, HISTORY_RUNS, NEED_RUNS};
use super::survivors;
use crate::core::record::JobRecord;
use crate::core::state::{FileKey, Scan, State};
use crate::core::{Error, Result};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// One way a past run sizes a later job, with the hash of what must be equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Like {
    Command(u64),
    Named(u64),
    Exact(u64),
    /// Ended any way, by command and by name: a lower bound on a reservation.
    FloorCommand(u64),
    FloorNamed(u64),
}

impl Like {
    /// How many of the last runs can matter: one more than sizing counts, as it leaves out the job itself.
    fn keep(self) -> usize {
        1 + match self {
            Like::Command(_) | Like::Named(_) | Like::FloorCommand(_) | Like::FloorNamed(_) => HISTORY_RUNS,
            Like::Exact(_) => NEED_RUNS,
        }
    }
}

/// What is kept of a record between calls.
#[derive(Debug, Clone, Copy)]
enum Class {
    /// Live, or naming survivors: read and given at every call.
    Whole,
    /// An ended run: read again only when it is among the last that size a live job.
    Past { ended: f64, submitted: f64, likes: [Option<Like>; 5] },
}

#[derive(Debug)]
struct Entry {
    key: FileKey,
    settled: bool,
    class: Class,
    seen: u64,
}

#[derive(Debug, Default)]
struct Index {
    dir: PathBuf,
    files: HashMap<String, Entry>,
    calls: u64,
}

static INDEX: Mutex<Option<Index>> = Mutex::new(None);

fn hash(x: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    x.hash(&mut h);
    h.finish()
}

/// The runs like `j` that a past run `j` can size (`past`), or that a live `j` is sized by (every key it has).
fn likes(j: &JobRecord, past: bool) -> [Option<Like>; 5] {
    let history = !past || memcheck::sizes_history(j);
    let floor = !past || memcheck::sizes_floor(j);
    let exact = !past || memcheck::sizes_runs(j);
    [
        history.then_some(j).and_then(memcheck::command_key).map(|k| Like::Command(hash(k))),
        history.then_some(j).and_then(memcheck::named_key).map(|k| Like::Named(hash(k))),
        // a missing `cmd` or `cwd` equals another missing one, as in the comparison of the records
        exact.then(|| Like::Exact(hash((j.get("cmd").map(|v| v.to_string()), j.get("cwd").map(|v| v.to_string()))))),
        floor.then_some(j).and_then(memcheck::command_key).map(|k| Like::FloorCommand(hash(k))),
        floor.then_some(j).and_then(memcheck::named_key).map(|k| Like::FloorNamed(hash(k))),
    ]
}

fn read(path: &Path) -> std::result::Result<JobRecord, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    JobRecord::parse(&text).map_err(|e| e.to_string())
}

/// See the module. Oldest submitted first, as `all_jobs`; `bad_files` are those read now that are no record.
pub fn runner_jobs(state: &State, me: Option<&JobRecord>) -> Result<Scan> {
    let mut held = INDEX.lock().map_err(|_| Error::Other("a thread panicked while it held the runner's job index".into()))?;
    let index = held.get_or_insert_with(Index::default);
    let dir = state.jobs_dir();
    if index.dir != dir {
        *index = Index { dir: dir.clone(), ..Index::default() };
    }
    index.calls += 1;
    let call = index.calls;
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            index.files.clear();
            return Ok(Scan { jobs: vec![], bad_records: 0, bad_files: vec![] });
        }
        Err(e) => return Err(Error::io("list", &dir, e)),
    };
    // taken before the first stat, so an age is never overstated
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| Error::Other(format!("the clock is before 1970: {e}")))?.as_nanos() as i64;
    // (place in the folder's listing, record)
    let mut out: Vec<(usize, JobRecord)> = Vec::new();
    // `me`'s record is given whatever its state
    let mine = me.map(|m| format!("{}.json", m.id()));
    let mut bad = Vec::new();
    // (place in the folder's listing, file name) of the past runs
    let mut past: Vec<(usize, String)> = Vec::new();
    for (place, e) in entries.enumerate() {
        let e = e.map_err(|e| Error::io("list", &dir, e))?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let key = match e.metadata() {
            Ok(md) => FileKey::of(&md),
            Err(e) => {
                bad.push((name, e.to_string()));
                continue;
            }
        };
        if let Some(k) = index.files.get_mut(&name) {
            if k.settled && k.key == key && matches!(k.class, Class::Past { .. }) && mine.as_ref() != Some(&name) {
                k.seen = call;
                past.push((place, name));
                continue;
            }
        }
        match read(&e.path()) {
            Ok(rec) => {
                let class = if rec.is_live() || rec.contains(survivors::KEY) {
                    Class::Whole
                } else {
                    // fallback: a run with no end or submit time sorts first, as the sizing sorts it
                    Class::Past { ended: rec.f64("ended").unwrap_or(0.0), submitted: rec.submitted(), likes: likes(&rec, true) }
                };
                let given = matches!(class, Class::Whole) || mine.as_ref() == Some(&name);
                index.files.insert(name.clone(), Entry { key, settled: key.settled_at(now), class, seen: call });
                if given {
                    out.push((place, rec));
                } else {
                    past.push((place, name));
                }
            }
            Err(cause) => bad.push((name, cause)),
        }
    }
    index.files.retain(|_, e| e.seen == call);

    // fallback: a key a record lacks sizes nothing, as in the comparison of the records
    let wanted: HashSet<Like> = out.iter().map(|(_, j)| j).filter(|j| j.is_live()).chain(me).flat_map(|j| likes(j, false)).flatten().collect();
    // per wanted key, its past runs as (ended, submitted, place, name)
    let mut found: HashMap<Like, Vec<(f64, f64, usize, &str)>> = HashMap::new();
    for (place, name) in &past {
        let Class::Past { ended, submitted, likes } = index.files[name].class else { continue };
        // fallback: a key a record lacks sizes nothing, as in the comparison of the records
        for like in likes.into_iter().flatten().filter(|l| wanted.contains(l)) {
            found.entry(like).or_default().push((ended, submitted, *place, name.as_str()));
        }
    }
    let mut pick: HashMap<&str, usize> = HashMap::new();
    for (like, mut runs) in found {
        runs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
        pick.extend(runs.iter().rev().take(like.keep()).map(|r| (r.3, r.2)));
    }
    for (name, place) in pick {
        match read(&dir.join(name)) {
            Ok(rec) => out.push((place, rec)),
            Err(cause) => bad.push((name.to_string(), cause)),
        }
    }
    out.sort_by(|a, b| a.1.submitted().total_cmp(&b.1.submitted()).then(a.0.cmp(&b.0)));
    Ok(Scan { jobs: out.into_iter().map(|(_, j)| j).collect(), bad_records: bad.len(), bad_files: bad })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::all_jobs;
    use crate::core::slots::{SlotDef, SlotName, Slots};
    use crate::run::backend::Backend;
    use crate::run::backfill::{self, View};
    use crate::run::fake::Fake;
    use crate::run::gpu::head_of_queue;
    use crate::run::gpuidle::waiters;
    use crate::run::memcheck::{need, reservation_why, SizeRule};
    use crate::run::on::queue_state;
    use crate::run::slots;
    use serde_json::{json, Value};

    const G: u64 = 1 << 30;

    fn put(state: &State, v: Value) {
        let mut r = JobRecord::from_value(v).unwrap();
        let g = state.lock_db().unwrap();
        state.write_job(&g, &mut r).unwrap();
    }

    fn past(i: usize, cmd: &str, cwd: &str, name: &str) -> Value {
        json!({"id": format!("p{i:03}"), "state": "done", "cmd": cmd, "cwd": cwd, "name": name, "project": "proj",
               "submitted": i as f64, "ended": 1000.0 + ((i * 7) % 100) as f64, "held_peak": (i as u64 + 1) << 20, "mem_peak": (i as u64 + 2) << 20})
    }

    /// A state with runs that size by command (a worktree among them), by name only and by exact command only.
    fn made(name: &str) -> (std::path::PathBuf, State) {
        let dir = crate::core::testutil::scratch(name);
        let state = State::new(dir.to_path_buf());
        state.ensure_dirs().unwrap();
        for i in 0..40 {
            put(&state, past(i, "make a", "/r/.worktrees/proj/x", "builda"));
        }
        for i in 40..60 {
            put(&state, past(i, "make other", "/r/proj", "buildb"));
        }
        for i in 60..80 {
            let mut v = past(i, "echo plain", "/elsewhere", "sh");
            v.as_object_mut().unwrap().remove("held_peak");
            put(&state, v);
        }
        for i in 80..90 {
            put(&state, past(i, "unrelated", "/nowhere", "zzz"));
        }
        for (id, cmd, cwd, n) in [("w1", "make a", "/r/proj", "none-such"), ("w2", "new command", "/r/proj", "buildb"), ("w3", "echo plain", "/elsewhere", "sh")] {
            put(&state, json!({"id": id, "state": "waiting", "cmd": cmd, "cwd": cwd, "name": n, "project": "proj", "submitted": 500.0}));
        }
        let mut left = past(90, "left", "/x", "left");
        left["survivors"] = json!([]);
        put(&state, left);
        (dir, state)
    }

    fn sizes(jobs: &[JobRecord], me: &JobRecord) -> String {
        format!("{:?} {:?} {:?}", need(me, jobs, SizeRule::History, None), need(me, jobs, SizeRule::Today, None), reservation_why(me, jobs, SizeRule::History, None))
    }

    #[test]
    fn the_list_sizes_every_live_job_as_all_records_do() {
        let (_dir, state) = made("jobscan-same");
        let all = all_jobs(&state).unwrap().jobs;
        let few = runner_jobs(&state, None).unwrap().jobs;
        for me in all.iter().filter(|j| j.is_live()) {
            assert_eq!(sizes(&few, me), sizes(&all, me), "{}", me.id());
        }
        assert!(few.len() < 35, "{} of {} records", few.len(), all.len());
        assert!(!few.iter().any(|j| j.str("name") == Some("zzz")), "a run that sizes no live job was given");
        assert!(few.iter().any(|j| j.id() == "p090"), "a record naming survivors is always given");
        let order: Vec<f64> = few.iter().map(|j| j.submitted()).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]), "{order:?}");
    }

    /// A killed run is no `done` run, yet its peak bounds a later reservation of the same job name.
    #[test]
    fn a_killed_run_of_the_job_name_reaches_the_runner() {
        let (_dir, state) = made("jobscan-killed");
        put(&state, json!({"id": "killed", "state": "failed", "cmd": "sim --old", "cwd": "/w", "name": "sweep", "project": "proj", "submitted": 10.0, "ended": 20.0, "held_peak": 3 * G, "mem_peak": 3 * G}));
        let me = JobRecord::from_value(json!({"id": "n", "state": "starting", "cmd": "sim --new", "cwd": "/w", "name": "sweep", "project": "proj"})).unwrap();
        let few = runner_jobs(&state, Some(&me)).unwrap().jobs;
        assert_eq!(need(&me, &few, SizeRule::History, None).0 .0, 3 * G);
    }

    #[test]
    fn a_job_not_yet_on_disk_is_sized_by_its_past_runs() {
        let (_dir, state) = made("jobscan-me");
        let me = JobRecord::from_value(json!({"id": "n", "state": "starting", "cmd": "unrelated", "cwd": "/nowhere"})).unwrap();
        let few = runner_jobs(&state, Some(&me)).unwrap().jobs;
        assert_eq!(sizes(&few, &me), sizes(&all_jobs(&state).unwrap().jobs, &me));
        assert!(few.iter().any(|j| j.str("name") == Some("zzz")));
    }

    #[test]
    fn changes_between_calls_show() {
        let (_dir, state) = made("jobscan-change");
        runner_jobs(&state, None).unwrap();
        // a waiter ends, a run appears, a record goes, a file is no record
        state.update_job("w1", |r| r.set("state", "stopped")).unwrap();
        put(&state, past(95, "new command", "/r/proj", "n"));
        std::fs::remove_file(state.job_path("w3")).unwrap();
        std::fs::write(state.job_path("torn"), "{").unwrap();
        let s = runner_jobs(&state, None).unwrap();
        let has = |id: &str| s.jobs.iter().any(|j| j.id() == id);
        assert!(!has("w1") && !has("w3") && has("p095") && has("w2"));
        assert_eq!((s.bad_records, s.bad_files[0].0.as_str()), (1, "torn.json"));
    }

    /// What the runners of the waiting jobs decide from `jobs`: each one's need and verdict, and the turns of the GPU, the slot
    /// and the machine queue. Free memory, the cap and the time are fixed, so two lists differ only in their records.
    fn decisions(jobs: &[JobRecord], now: f64) -> Vec<String> {
        let be = Fake::new();
        let held_of = |cg: &str| be.cgroup_held(cg).map_err(|e| e.to_string());
        let mut r = memcheck::reading(&be, jobs).unwrap();
        (r.avail, r.total, r.jobs_cap, r.jobs_used) = (8 * G, 64 * G, 12 * G, 4 * G);
        let v = View { r: &r, now, held_of: &held_of, gpu: None, rule: SizeRule::History };
        let slots: Slots = [(SlotName::parse("build").unwrap(), SlotDef { count: 1, paths: vec![] })].into();
        let mut out = vec![format!("gpu head {}; waiters {:?}", head_of_queue(jobs, "none"), waiters(jobs, "run"))];
        for me in jobs.iter().filter(|j| j.is_live() && j.state() != "running") {
            let need = memcheck::need(me, jobs, SizeRule::History, r.ceiling());
            let d = backfill::decide(me, &need, jobs, &v);
            let slot = me.contains("slot_ask").then(|| slots::decide(me, jobs, &slots).unwrap());
            let on = me.contains("on").then(|| queue_state(jobs, me));
            out.push(format!("{}: {need:?} {d:?} {slot:?} {on:?}", me.id()));
        }
        out
    }

    #[test]
    fn the_runner_decides_on_its_list_as_on_all_records() {
        let dir = crate::core::testutil::scratch("jobscan-decide");
        let state = State::new(dir.to_path_buf());
        state.ensure_dirs().unwrap();
        let now = 1_000_000.0;
        let done = |id: &str, state: &str, cmd: &str, name: &str, held: u64| json!({"id": id, "state": state, "cmd": cmd, "cwd": "/w", "name": name, "project": "proj", "submitted": 10.0, "ended": 20.0, "held_peak": held});
        // what sizes: by command, by job name only, by exact command only (a failed run); the rest sizes no one
        put(&state, done("past-cmd", "done", "fit", "a", G));
        put(&state, done("past-cmd2", "done", "fit", "a", G));
        put(&state, done("past-name", "done", "old words", "sweep", 2 * G));
        put(&state, done("past-exact", "failed", "sim", "sh", 6 * G));
        for i in 0..30 {
            put(&state, done(&format!("other{i:02}"), "done", "other", "zzz", 7 * G));
        }
        for v in [
            json!({"id": "run", "state": "running", "started": now - 400.0, "eta": "1h", "mem_reserve": 4 * G, "submitted": 30.0, "gpu": true, "slot_ask": ["build"], "slot_held": [{"name": "build", "index": 0}], "on": "node"}),
            json!({"id": "w1", "state": "waiting", "mem_wait": "x", "cmd": "fit", "cwd": "/w", "mem_limit": "10G", "submitted": 41.0, "eta": "10m", "slot_ask": ["build"], "slot_queued_at": 41.0}),
            json!({"id": "w2", "state": "waiting", "mem_wait": "x", "cmd": "new words", "cwd": "/w", "name": "sweep", "project": "proj", "submitted": 42.0, "eta": "10m"}),
            json!({"id": "w3", "state": "waiting", "mem_wait": "x", "cmd": "sim", "cwd": "/w", "name": "sh", "submitted": 43.0}),
            json!({"id": "after", "state": "waiting", "after": ["run", "past-cmd"], "cmd": "plot", "cwd": "/w", "submitted": 44.0}),
            json!({"id": "gpu1", "state": "queued", "gpu": true, "cmd": "g", "cwd": "/w", "queued_at": 45.0, "submitted": 45.0}),
            json!({"id": "node1", "state": "waiting", "on": "node", "queued_at": 46.0, "submitted": 46.0}),
            json!({"id": "held", "state": "held", "cmd": "fit", "cwd": "/w", "submitted": 47.0, "after": ["run"]}),
        ] {
            put(&state, v);
        }
        let all = all_jobs(&state).unwrap().jobs;
        let few = runner_jobs(&state, None).unwrap().jobs;
        assert!(few.len() < 12, "{} of {} records", few.len(), all.len());
        let want = decisions(&all, now);
        assert_eq!(decisions(&few, now), want);
        // hand-computed: 1.25 x what the past run held, under --mem 10G; the first waiter fits in the 8 GB free and starts
        let line = |id: &str| want.iter().find(|l| l.starts_with(&format!("{id}:"))).unwrap().clone();
        assert!(line("w1").contains(&format!("Reservation({})", G + G / 4)) && line("w1").contains("verdict: Start"), "{}", line("w1"));
        assert!(line("w2").contains(&format!("Reservation({})", 2 * G + G / 2)), "{}", line("w2"));
        assert!(line("w3").contains(&format!("Reservation({})", 6 * G + 3 * G / 2)), "{}", line("w3"));
    }
}
