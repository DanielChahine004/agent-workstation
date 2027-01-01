//! What a replay of admission rules needs and the job records lack: one line of [`FILE`] in the state folder per admission
//! decision (what the manager counted for every job) and per memory kill, and per running job a downsampled series of the
//! memory it held ([`Series`], fed by the memory guard's own reading). A queued job writes one line when it is queued and one
//! when it is admitted, none per look in between. Sizes are bytes; no command, path or name is written.
//!
//! Writing is never allowed to fail or hold up what it records: a failure is a named, counted fallback.

use super::backend::Backend;
use super::backfill::Passed;
use super::memcheck::{self, HeldBytes, ReserveBasis, ReserveSource, Reservation, Reading, RunCount};
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::{self, write_atomic, FileLock, Mode, State};
use crate::core::{fallback, when};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FILE: &str = "mem_log.jsonl";
/// Held while [`FILE`] is appended to or rewritten.
const LOCK: &str = "mem_log.lock";
/// Looks at a busy lock before the line is given up, [`LOCK_WAIT`] apart.
const LOCK_TRIES: u32 = 20;
const LOCK_WAIT: Duration = Duration::from_millis(5);
/// The record key of the [`Line::Kill`] of a job killed for memory.
pub const KILL_KEY: &str = "mem_kill";
/// Folder of the state folder that holds one [`Series`] per job.
pub const SERIES_DIR: &str = "memseries";
/// The least time between two points of a new series.
pub const GAP_S: f64 = 10.0;
/// The most points of a series.
pub const MAX_POINTS: usize = 360;

/// A size in bytes that is neither a held nor a reserved figure: a cap, a total, `--mem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Bytes(pub u64);

/// What [`FILE`] keeps: config keys `mem_log_days` and `mem_log_mb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub days: u64,
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { days: 30, bytes: 5_000_000 }
    }
}

impl Limits {
    pub fn of(cfg: &Config) -> Limits {
        Limits { days: u64::from(cfg.mem_log_days), bytes: u64::from(cfg.mem_log_mb) * 1_000_000 }
    }
}

/// One job as the manager counted it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobPicture {
    pub id: String,
    /// Since the command started; for a job let past the wait that has not started, since it was let past.
    pub age_s: f64,
    /// None: the reading failed.
    pub held: Option<HeldBytes>,
    pub reserved: Reservation,
    pub reserve_source: ReserveSource,
    /// The runs a reservation from history rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_runs: Option<RunCount>,
    /// The most it had held in this run, where its figure was sized from that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<HeldBytes>,
    /// What the job added to the memory kept free beside what is held.
    pub counted: Bytes,
}

/// The machine and the jobs slice at that moment.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub cap: Bytes,
    pub jobs_used: Bytes,
    pub avail: Bytes,
}

impl Totals {
    fn of(r: &Reading) -> Totals {
        Totals { cap: Bytes(r.jobs_cap), jobs_used: Bytes(r.jobs_used), avail: Bytes(r.avail) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Admitted,
    Queued,
    Refused,
}

/// Which command decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Runner,
    Run,
    Start,
}

/// The job that asks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Newcomer {
    pub mem_request: Option<Bytes>,
    pub reserve: Reservation,
    pub reserve_source: ReserveSource,
    /// The runs a reservation from history rests on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_runs: Option<RunCount>,
    /// It came with `--queue`.
    pub queued: bool,
}

/// Which limit a memory kill hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KillLimit {
    JobsCap,
    OwnLimit,
    Machine,
    Other,
}

impl KillLimit {
    /// From the words of the kill note (`oom::oom_limit` and the posix back-end's).
    pub fn of(note: &str) -> KillLimit {
        if note.contains(" jobs cap)") {
            KillLimit::JobsCap
        } else if note.contains("limit: --mem ") {
            KillLimit::OwnLimit
        } else if note.contains("the machine ran out of memory") {
            KillLimit::Machine
        } else {
            KillLimit::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub t: f64,
    /// None: `job run` refused before there was a job.
    pub id: Option<String>,
    pub decision: Outcome,
    pub via: Via,
    /// Looks after the first, up to the one that admitted; on admissions only.
    pub rechecks: Option<u32>,
    pub totals: Totals,
    pub jobs: Vec<JobPicture>,
    pub newcomer: Newcomer,
    /// The waiting job this admission was let past.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed_head: Option<String>,
    /// That job's start could not be estimated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub head_start_unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kill {
    pub t: f64,
    pub id: String,
    pub limit: KillLimit,
    pub held_peak: Option<HeldBytes>,
    /// None: the machine or the jobs slice could not be read.
    pub totals: Option<Totals>,
    /// The other jobs; the killed one is `id`.
    pub jobs: Vec<JobPicture>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Line {
    Decision(Decision),
    Kill(Kill),
}

/// By hand: a derived tagged enum reads numbers through a buffer that `arbitrary_precision` (Cargo.toml) breaks.
impl<'de> Deserialize<'de> for Line {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Line, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v.get("kind").and_then(serde_json::Value::as_str) {
            Some("decision") => serde_json::from_value(v).map(Line::Decision),
            Some("kill") => serde_json::from_value(v).map(Line::Kill),
            other => return Err(D::Error::custom(format!("no line of the memory log: kind {other:?}"))),
        }
        .map_err(D::Error::custom)
    }
}

impl Line {
    pub fn t(&self) -> f64 {
        match self {
            Line::Decision(d) => d.t,
            Line::Kill(k) => k.t,
        }
    }
}

fn tenth(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Every job but `skip` that runs, is paused, or was let past the wait, as `memcheck::kept` counts it. `held_of` gives a
/// cgroup's held memory, None when it cannot be read.
pub fn picture(jobs: &[JobRecord], skip: &str, now: f64, held_of: &dyn Fn(&str) -> Option<u64>) -> Vec<JobPicture> {
    let mut out: Vec<JobPicture> = jobs
        .iter()
        .filter(|j| j.id() != skip)
        .filter_map(|j| {
            let f = memcheck::figure(j, now)?;
            let held = j.str("cgroup").filter(|c| !c.is_empty()).and_then(held_of);
            Some(JobPicture { id: j.id().to_string(), age_s: tenth(f.age_s), held: held.map(HeldBytes), reserved: f.reserved, reserve_source: f.source, reserve_runs: f.runs, peak: f.peak, counted: Bytes(f.counted(held)) })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn held_by(be: &dyn Backend) -> impl Fn(&str) -> Option<u64> + '_ {
    |cg| super::cgroup::held_or_gone(cg, be.cgroup_held(cg))
}

/// Log one decision about `me`, which needs `need`. `jobs` and `r` are what the decision was taken on.
#[allow(clippy::too_many_arguments)]
pub fn decision(state: &State, limits: Limits, be: &dyn Backend, jobs: &[JobRecord], r: &Reading, me: &JobRecord, need: (Reservation, ReserveBasis), id: Option<&str>, decision: Outcome, via: Via, rechecks: Option<u32>, passed: Option<&Passed>) {
    let now = when::now();
    let line = Line::Decision(Decision {
        t: tenth(now),
        id: id.map(str::to_string),
        decision,
        via,
        rechecks,
        totals: Totals::of(r),
        // fallback: a refused `job run` has no job, so there is none to leave out
        jobs: picture(jobs, id.unwrap_or(""), now, &held_by(be)),
        newcomer: Newcomer { mem_request: memcheck::mem_limit(me).map(Bytes), reserve: need.0, reserve_source: need.1.source, reserve_runs: need.1.runs, queued: me.bool("queue") == Some(true) },
        passed_head: passed.map(|p| p.id.clone()),
        head_start_unknown: passed.is_some_and(|p| !p.start_known),
    });
    append(state.dir(), limits, &line);
}

/// Log the memory kill of job `id`, told by `note`, and put the same line on its record.
pub fn kill(state: &State, limits: Limits, be: &dyn Backend, id: &str, note: &str) {
    // the memory guard calls this after the record says `failed`: named as `me`, so the list holds it either way
    let killed = match state.read_job_opt(id) {
        Ok(r) => r,
        Err(e) => {
            fallback::used("memory log", format!("{id}: {e}"), "a kill line without its held peak");
            None
        }
    };
    let jobs = match super::jobscan::runner_jobs(state, killed.as_ref()) {
        Ok(a) => a.jobs,
        Err(e) => {
            fallback::used("memory log", format!("{id}: the job records cannot be read: {e}"), "no line for this kill");
            return;
        }
    };
    let totals = match memcheck::reading(be, &jobs) {
        Ok(r) => Some(Totals::of(&r)),
        Err(e) => {
            fallback::used("memory log", format!("{id}: {e}"), "a kill line without the totals");
            None
        }
    };
    let now = when::now();
    let line = Line::Kill(Kill {
        t: tenth(now),
        id: id.to_string(),
        limit: KillLimit::of(note),
        held_peak: jobs.iter().find(|j| j.id() == id).and_then(memcheck::held_peak),
        totals,
        jobs: picture(&jobs, id, now, &held_by(be)),
    });
    append(state.dir(), limits, &line);
    let kept = serde_json::to_value(&line).map_err(|e| e.to_string()).and_then(|v| state.update_job(id, |r| r.set(KILL_KEY, v)).map_err(|e| e.to_string()));
    if let Err(e) = kept {
        fallback::used("memory log", format!("{id}: {e}"), "the kill's record without the picture");
    }
}

/// Append `line`; a failure is said and counted, never returned.
pub fn append(dir: &Path, limits: Limits, line: &Line) {
    if state::is_shadow() {
        return;
    }
    if let Err(e) = try_append(dir, limits, line) {
        fallback::used("memory log", e, "no line for this event");
    }
}

fn try_append(dir: &Path, limits: Limits, line: &Line) -> Result<(), String> {
    let mut text = serde_json::to_string(line).map_err(|e| e.to_string())?;
    text.push('\n');
    let lock = dir.join(LOCK);
    let mut held = None;
    for _ in 0..LOCK_TRIES {
        held = FileLock::try_acquire(&lock).map_err(|e| e.to_string())?;
        if held.is_some() {
            break;
        }
        std::thread::sleep(LOCK_WAIT);
    }
    let _held = held.ok_or_else(|| format!("{} stays locked", lock.display()))?;
    let path = dir.join(FILE);
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let oldest = line.t() - (limits.days * 86_400) as f64;
    let mut torn = false;
    match std::fs::File::open(&path) {
        Ok(mut f) => {
            let len = f.metadata().map_err(io)?.len();
            if len > 0 {
                let mut first = String::new();
                std::io::BufReader::new(&mut f).read_line(&mut first).map_err(io)?;
                // a day of slack, so that the file is not rewritten at every append
                let aged = serde_json::from_str::<Line>(&first).is_ok_and(|l| l.t() < oldest - 86_400.0);
                if aged || len + text.len() as u64 > limits.bytes {
                    trim(&path, oldest, limits.bytes, text.len() as u64)?;
                }
                f = std::fs::File::open(&path).map_err(io)?;
                if f.metadata().map_err(io)?.len() > 0 {
                    f.seek(SeekFrom::End(-1)).map_err(io)?;
                    let mut last = [0u8];
                    f.read_exact(&mut last).map_err(io)?;
                    torn = last != *b"\n";
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(e)),
    }
    if torn {
        text.insert(0, '\n');
    }
    state::append(&path, text.as_bytes()).map_err(|e| e.to_string())
}

/// Rewrite the file without the lines older than `oldest` and, when `incoming` bytes would not fit under `max`, without its
/// oldest ones down to 9/10 of `max`.
fn trim(path: &Path, oldest: f64, max: u64, incoming: u64) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let kept: Vec<&[u8]> = bytes.split(|b| *b == b'\n').filter(|l| serde_json::from_slice::<Line>(l).is_ok_and(|x| x.t() >= oldest)).collect();
    let mut size: u64 = kept.iter().map(|l| l.len() as u64 + 1).sum();
    let mut from = 0;
    if size + incoming > max {
        let to = (max / 10 * 9).saturating_sub(incoming);
        while size > to && from < kept.len() {
            size -= kept[from].len() as u64 + 1;
            from += 1;
        }
    }
    let mut out = Vec::new();
    for l in &kept[from..] {
        out.extend_from_slice(l);
        out.push(b'\n');
    }
    write_atomic(path, &out, Mode::Default).map_err(|e| e.to_string())
}

/// The lines of the log and the number that could not be read; `None` when there is no file.
pub fn read(dir: &Path) -> Result<Option<(Vec<Line>, usize)>, String> {
    let path = dir.join(FILE);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let (mut lines, mut bad) = (Vec::new(), 0);
    for raw in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match serde_json::from_slice::<Line>(raw) {
            Ok(l) => lines.push(l),
            // fallback: a line that does not parse is counted, and `job mem-log` says how many
            Err(_) => bad += 1,
        }
    }
    Ok(Some((lines, bad)))
}

/// The memory one job held over its life: `(Unix seconds, anon + shmem)`, at least [`Series::gap_s`] apart and at most
/// [`MAX_POINTS`]. Over that, the gap doubles and every other point goes; the first, the last and the highest stay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Series {
    pub gap_s: f64,
    pub points: Vec<(f64, HeldBytes)>,
}

impl Default for Series {
    fn default() -> Self {
        Series { gap_s: GAP_S, points: Vec::new() }
    }
}

/// What [`Series::push`] did, which says what [`save_series`] has to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    /// Not due: nothing changed.
    No,
    /// One point more at the end.
    Added,
    /// The list was thinned, or is new: the whole of it has to be written.
    Whole,
}

impl Series {
    /// Take the reading `held` of time `t` if it is due.
    pub fn push(&mut self, t: f64, held: HeldBytes) -> Pushed {
        if self.points.last().is_some_and(|p| t - p.0 < self.gap_s) {
            return Pushed::No;
        }
        self.points.push((tenth(t), held));
        if self.points.len() > MAX_POINTS {
            let last = self.points.len() - 1;
            // fallback: the list is not empty here
            let peak = (0..=last).max_by_key(|i| self.points[*i].1).unwrap_or(0);
            let mut i = 0;
            self.points.retain(|_| {
                let keep = i % 2 == 0 || i == last || i == peak;
                i += 1;
                keep
            });
            self.gap_s *= 2.0;
            return Pushed::Whole;
        }
        if self.points.len() == 1 {
            Pushed::Whole
        } else {
            Pushed::Added
        }
    }
}

pub fn series_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(SERIES_DIR).join(format!("{id}.jsonl"))
}

/// The first line of a series file; each further line is one `[t, bytes]` point.
#[derive(Serialize, Deserialize)]
struct SeriesHead {
    gap_s: f64,
}

fn parse_series(text: &str) -> Result<Series, String> {
    let mut lines = text.lines();
    let head: SeriesHead = serde_json::from_str(lines.next().ok_or("an empty file")?).map_err(|e| e.to_string())?;
    let points = lines.map(serde_json::from_str).collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    Ok(Series { gap_s: head.gap_s, points })
}

/// The series kept for job `id`, an empty one when there is none. One that cannot be read is said and counted, and started anew.
pub fn load_series(dir: &Path, id: &str) -> Series {
    let path = series_path(dir, id);
    let read = match std::fs::read_to_string(&path) {
        Ok(text) => parse_series(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Series::default(),
        Err(e) => Err(e.to_string()),
    };
    // fallback: the series is a record beside the job, which runs on; said and counted
    read.unwrap_or_else(|e| {
        fallback::used("held-memory series", format!("{}: {e}", path.display()), "a new series");
        Series::default()
    })
}

/// Write what `pushed` changed: one appended line, or the whole file in place of the old one.
pub fn save_series(dir: &Path, id: &str, series: &Series, pushed: Pushed) -> Result<(), String> {
    let path = series_path(dir, id);
    let line = |v: &(f64, HeldBytes)| serde_json::to_string(v).map(|s| s + "\n").map_err(|e| e.to_string());
    match (pushed, series.points.last()) {
        (Pushed::Added, Some(last)) => {
            let text = line(last)?;
            state::open_append(&path).map_err(|e| e.to_string())?.write_all(text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
        }
        (Pushed::Whole, _) => {
            state::create_dir_all(&dir.join(SERIES_DIR)).map_err(|e| e.to_string())?;
            let mut text = serde_json::to_string(&SeriesHead { gap_s: series.gap_s }).map_err(|e| e.to_string())? + "\n";
            for p in &series.points {
                text += &line(p)?;
            }
            write_atomic(&path, text.as_bytes(), Mode::Default).map_err(|e| e.to_string())
        }
        (Pushed::No, _) | (Pushed::Added, None) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use crate::run::fake::Fake;

    const G: u64 = 1 << 30;

    fn j(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    fn lines(dir: &Path) -> Vec<Line> {
        read(dir).unwrap().expect("a file").0
    }

    fn line(t: f64, id: &str) -> Line {
        Line::Kill(Kill { t, id: id.into(), limit: KillLimit::Other, held_peak: None, totals: None, jobs: vec![] })
    }

    #[test]
    fn a_decision_line_carries_what_was_counted_for_each_job() {
        let dir = scratch("memlog_decision");
        let st = State::new(&dir);
        let be = Fake::new();
        be.cg_held.lock().unwrap().extend([("/a".to_string(), G), ("/b".to_string(), 3 * G)]);
        let now = when::now();
        let jobs = [
            // young: 4 GB reserved, 1 GB held, so 3 GB are kept beside it
            JobRecord::from_value(serde_json::json!({"id": "a", "state": "running", "started": now - 30.0, "mem_reserve": 4 * G, "mem_reserve_why": "x", "cgroup": "/a"})).unwrap(),
            // past 120 s: nothing is kept for it
            JobRecord::from_value(serde_json::json!({"id": "b", "state": "running", "started": now - 600.0, "mem_limit": "5G", "cgroup": "/b"})).unwrap(),
            // let past the wait, not started: all of its claim is kept
            JobRecord::from_value(serde_json::json!({"id": "c", "state": "waiting", "mem_admitted": now - 2.0, "mem_claim": 2 * G})).unwrap(),
            j(r#"{"id":"d","state":"waiting"}"#),
            j(r#"{"id":"e","state":"done","started":5.0}"#),
        ];
        let me = j(r#"{"id":"me","state":"waiting","mem_limit":"6G","queue":true}"#);
        let r = Reading { avail: 30 * G, total: 64 * G, jobs_cap: 12 * G, jobs_used: 4 * G, running: vec![], paused: vec![], paused_held: HeldBytes(0) };
        for (i, o) in [Outcome::Admitted, Outcome::Queued, Outcome::Refused].into_iter().enumerate() {
            decision(&st, Limits::default(), &be, &jobs, &r, &me, (Reservation(6 * G), ReserveSource::MemLimit.into()), Some("me"), o, Via::Runner, None, None);
            assert_eq!(lines(&dir).len(), i + 1, "one line per decision");
        }
        let Line::Decision(d) = lines(&dir).remove(1) else { panic!("a decision") };
        assert_eq!(d.decision, Outcome::Queued);
        assert_eq!(d.totals, Totals { cap: Bytes(12 * G), jobs_used: Bytes(4 * G), avail: Bytes(30 * G) });
        assert_eq!(d.newcomer, Newcomer { mem_request: Some(Bytes(6 * G)), reserve: Reservation(6 * G), reserve_source: ReserveSource::MemLimit, reserve_runs: None, queued: true });
        let seen: Vec<_> = d.jobs.iter().map(|p| (p.id.as_str(), p.held, p.reserved.0, p.reserve_source, p.counted.0)).collect();
        assert_eq!(seen, [
            ("a", Some(HeldBytes(G)), 4 * G, ReserveSource::History, 3 * G),
            ("b", Some(HeldBytes(3 * G)), 5 * G, ReserveSource::MemLimit, 2 * G),
            ("c", None, 2 * G, ReserveSource::Claim, 2 * G),
        ]);
        assert!((d.jobs[0].age_s - 30.0).abs() < 5.0 && (d.jobs[1].age_s - 600.0).abs() < 5.0);
    }

    #[test]
    fn the_log_keeps_its_days_and_its_bytes() {
        let dir = scratch("memlog_trim");
        let day = 86_400.0;
        let lim = Limits { days: 30, bytes: 5_000_000 };
        append(&dir, lim, &line(1000.0 * day, "old"));
        append(&dir, lim, &line(1010.0 * day, "mid"));
        append(&dir, lim, &line(1032.0 * day, "new"));
        let ids: Vec<String> = lines(&dir).iter().map(|l| match l { Line::Kill(k) => k.id.clone(), Line::Decision(_) => unreachable!() }).collect();
        assert_eq!(ids, ["mid", "new"], "a line 32 days old is gone, one 22 days old stays");
        let one = std::fs::metadata(dir.join(FILE)).unwrap().len() / 2;
        let small = Limits { days: 30, bytes: one * 10 };
        for i in 0..100 {
            append(&dir, small, &line(1032.0 * day + f64::from(i), "new"));
            assert!(std::fs::metadata(dir.join(FILE)).unwrap().len() <= small.bytes);
        }
        let kept = lines(&dir);
        assert!(kept.len() >= 8, "{}", kept.len());
        assert_eq!(kept.last().unwrap().t(), 1032.0 * day + 99.0, "the newest is there");
    }

    #[test]
    fn a_failed_write_is_a_counted_fallback_and_nothing_else() {
        let dir = scratch("memlog_failed");
        std::fs::create_dir(dir.join(FILE)).unwrap();
        let before = fallback::own::count();
        append(&dir, Limits::default(), &line(1.0, "x"));
        assert_eq!(fallback::own::count() - before, 1);
    }

    #[test]
    fn the_limit_of_a_kill_is_read_from_its_note() {
        use crate::run::oom;
        assert_eq!(KillLimit::of(&oom::kill_note(1, "limit: the 12.0 GB jobs cap", "")), KillLimit::JobsCap);
        assert_eq!(KillLimit::of(&oom::kill_note(1, "limit: --mem 4G", "; peak 1.0 GB")), KillLimit::OwnLimit);
        assert_eq!(KillLimit::of(&oom::kill_note(1, "the machine ran out of memory", "")), KillLimit::Machine);
    }

    #[test]
    fn a_kill_puts_the_picture_on_the_record_and_in_the_log() {
        let dir = scratch("memlog_kill");
        let st = State::new(&dir);
        st.ensure_dirs().unwrap();
        let be = Fake::new();
        be.set_used(11 * G);
        be.cg_held.lock().unwrap().insert("/b".into(), 7 * G);
        let now = when::now();
        for v in [
            serde_json::json!({"id": "1217-100000-aa01", "state": "running", "started": now - 40.0, "held_peak": 3 * G, "cgroup": "/a"}),
            serde_json::json!({"id": "1217-100001-bb02", "state": "running", "started": now - 400.0, "mem_need": 8 * G, "cgroup": "/b"}),
        ] {
            let mut r = JobRecord::from_value(v).unwrap();
            let g = st.lock_db().unwrap();
            st.write_job(&g, &mut r).unwrap();
        }
        kill(&st, Limits::default(), &be, "1217-100000-aa01", &crate::run::oom::kill_note(1, "limit: the 12.0 GB jobs cap", ""));
        let Line::Kill(k) = lines(&dir).remove(0) else { panic!("a kill") };
        assert_eq!((k.id.as_str(), k.limit, k.held_peak), ("1217-100000-aa01", KillLimit::JobsCap, Some(HeldBytes(3 * G))));
        assert_eq!(k.totals.map(|t| t.jobs_used), Some(Bytes(11 * G)));
        assert_eq!(k.jobs.iter().map(|p| (p.id.as_str(), p.held, p.reserved.0)).collect::<Vec<_>>(), [("1217-100001-bb02", Some(HeldBytes(7 * G)), 8 * G)]);
        let rec = st.read_job("1217-100000-aa01").unwrap();
        let on: Line = serde_json::from_value(rec.get(KILL_KEY).expect("on the record").clone()).unwrap();
        assert_eq!(on, Line::Kill(k));
    }

    /// The memory guard logs the kill of a frozen job after its record says `failed`.
    #[test]
    fn the_kill_line_of_an_ended_job_keeps_its_held_peak() {
        let dir = scratch("memlog_kill_ended");
        let st = State::new(&dir);
        st.ensure_dirs().unwrap();
        let mut r = JobRecord::from_value(serde_json::json!({"id": "1217-100000-aa01", "state": "failed", "ended": when::now(), "held_peak": 3 * G})).unwrap();
        st.write_job(&st.lock_db().unwrap(), &mut r).unwrap();
        kill(&st, Limits::default(), &Fake::new(), "1217-100000-aa01", &crate::run::oom::kill_note(1, "limit: --mem 4G", ""));
        let Line::Kill(k) = lines(&dir).remove(0) else { panic!("a kill") };
        assert_eq!(k.held_peak, Some(HeldBytes(3 * G)));
    }

    #[test]
    fn a_series_of_a_day_stays_within_360_points_and_keeps_first_last_and_peak() {
        let dir = scratch("memlog_series");
        let mut s = Series::default();
        let mut taken = Vec::new();
        // one reading a second for 24 h, the peak early in the second hour
        for i in 0..86_400u64 {
            let held = HeldBytes(if i == 4000 { 9 * G } else { G + i });
            let pushed = s.push(1_000_000.0 + i as f64, held);
            if pushed != Pushed::No {
                save_series(&dir, "x", &s, pushed).unwrap();
                taken.push((1_000_000.0 + i as f64, held));
                assert!(s.points.len() <= MAX_POINTS);
                assert_eq!(s.points.first(), taken.first());
                assert_eq!(s.points.last(), taken.last());
                assert_eq!(s.points.iter().map(|p| p.1).max(), taken.iter().map(|p| p.1).max());
            }
        }
        assert!(taken.iter().any(|p| p.1 == HeldBytes(9 * G)), "4000 s is a multiple of the gap then");
        assert!(s.points.iter().any(|p| p.1 == HeldBytes(9 * G)));
        assert!(s.points.len() >= 150 && s.points.len() <= 360, "{}", s.points.len());
        assert!(s.points.windows(2).all(|w| w[1].0 - w[0].0 >= GAP_S));
        assert_eq!(load_series(&dir, "x"), s, "appends and rewrites leave the file as the list");
    }

    #[test]
    fn the_guard_keeps_a_series_from_its_own_reading() {
        let dir = scratch("memlog_guard");
        let st = State::new(&dir);
        st.ensure_dirs().unwrap();
        let be = Fake::new();
        let mut r = j(r#"{"id":"1217-100000-aa01","state":"running","started":5.0,"cgroup":"/a"}"#);
        st.write_job(&st.lock_db().unwrap(), &mut r).unwrap();
        let mut g = crate::run::memguard::Guard::new();
        for n in 0..25u64 {
            be.cg_held.lock().unwrap().insert("/a".into(), G + n);
            g.step(&st, &be, 1000.0 + n as f64).unwrap();
        }
        assert_eq!(load_series(&dir, "1217-100000-aa01").points, [(1000.0, HeldBytes(G)), (1010.0, HeldBytes(G + 10)), (1020.0, HeldBytes(G + 20))]);
    }
}
