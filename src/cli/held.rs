//! Held jobs: the chain of what a held job waits for, start, cancel, repoint, again, the OK flag, and the idle switch
//! (job.py:360-960).

use super::ctx::{Ctx, Fail, Res};
use super::register::{gated_review, lockout_of, scoring_inside_job, Submitted};
use crate::core::record::{JobRecord, JobState};
use crate::core::state::{write_atomic, Mode};
use crate::core::units::JobMem;
use crate::core::{when, Error};
use crate::run::env::{ensure_pyhook, make_env, scrub_env};
use crate::run::backend::stamp;
use crate::run::commit::CodeState;
use crate::run::launch::launch;
use crate::run::memlog;
use crate::run::{diskfloor, lockout, memcheck, platform, preflight, review};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// What `job again` copies from an ended job: the request, never the outcome.
const AGAIN_KEYS: [&str; 41] = [
    crate::cmdcard::desk::KEY, "cmd", "cwd", "project", "name", "name_set", "why", "step", "step_short", "step_from", "step_tree", "by", "session", "eta", "gpu", "on_gpu", "threads", "out", "disk", "mem_limit", "nice", "needs_ok", "review", "review_gate", "check", "expect_fail", "score", "here", "timing", "sealed_dirs", "sealed_make_dirs", "allow_sealed_readable", "on", "code", "code_dir", "share", "fetch", "fetch_to", "externals", "run_cmd", "slot_ask",
];

pub fn purpose(rec: &JobRecord) -> String {
    // fallback: a record with no name or why is shown by its ID, as Python
    let t = ["why", "name"].iter().find_map(|k| rec.str(k).filter(|s| !s.is_empty())).unwrap_or_else(|| rec.id());
    crate::run::reason::clip(t, 80)
}

/// Whether the run takes a GPU: the PC's (`gpu`) or its `--on` machine's (`on_gpu`).
fn uses_gpu(rec: &JobRecord) -> bool {
    rec.bool("gpu") == Some(true) || rec.bool("on_gpu") == Some(true)
}

/// Whether the run takes the GPU of a machine others use (`--on`).
fn uses_shared_gpu(rec: &JobRecord) -> bool {
    rec.bool("on_gpu") == Some(true) || (uses_gpu(rec) && rec.str("on").is_some_and(|o| !o.is_empty()))
}

/// A GPU job of this PC that waits for other runs (`--after`).
pub fn chained_gpu(rec: &JobRecord) -> bool {
    rec.bool("gpu") == Some(true) && !uses_shared_gpu(rec) && !after_of(rec).is_empty()
}

/// A held job needs the user's OK unless its flag says false; a run on a shared machine's GPU always does.
pub fn needs_ok(rec: &JobRecord) -> bool {
    uses_shared_gpu(rec) || rec.contains(crate::cmdcard::desk::KEY) || rec.get("needs_ok").is_none_or(truthy)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn after_of(rec: &JobRecord) -> Vec<String> {
    // fallback: a record with no dependencies has none
    rec.get("after").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// The problem a chain walk found.
pub enum Bad {
    Gone(String),
    State(String, JobRecord),
    /// A held dependency that waits for `.0` again, and the run that waits for it (`.1`).
    Cycle(String, JobRecord),
}

pub type Getter<'a> = &'a dyn Fn(&str) -> Option<JobRecord>;

/// `(held dependencies of rec, dependencies first; the first dependency that can never finish)`.
pub fn walk_chain(rec: &JobRecord, get: Getter) -> (Vec<JobRecord>, Option<Bad>) {
    fn walk(j: &JobRecord, path: &HashSet<String>, seen: &mut HashSet<String>, order: &mut Vec<JobRecord>, get: Getter) -> Option<Bad> {
        for d in after_of(j) {
            if path.contains(&d) {
                return Some(Bad::Cycle(d, j.clone()));
            }
            if !seen.insert(d.clone()) {
                continue;
            }
            let Some(dep) = get(&d) else { return Some(Bad::Gone(d)) };
            if dep.state() == "held" {
                let mut p2 = path.clone();
                p2.insert(d.clone());
                if let Some(bad) = walk(&dep, &p2, seen, order, get) {
                    return Some(bad);
                }
                order.push(dep);
            } else if !dep.is_live() && dep.state() != "done" {
                return Some(Bad::State(d, dep));
            }
        }
        None
    }
    let (mut order, mut seen) = (Vec::new(), HashSet::from([rec.id().to_string()]));
    let bad = walk(rec, &HashSet::from([rec.id().to_string()]), &mut seen, &mut order, get);
    (order, bad)
}

/// Why a held job can never start because of what it waits for, in plain words; None if its chain is alive.
pub fn dead_dep(rec: &JobRecord, get: Getter) -> Option<String> {
    match walk_chain(rec, get).1? {
        Bad::Gone(_) => Some("waits for a run whose record is gone".into()),
        Bad::Cycle(_, dep) => Some(format!("waits in a circle with {}", purpose(&dep))),
        Bad::State(_, dep) => {
            let ended = if dep.state() == "failed" { "failed".to_string() } else { format!("was {}", dep.state()) };
            Some(format!("waits for a run that {ended}: {}", purpose(&dep)))
        }
    }
}

/// Why a held job cannot start by itself: its stored `blocked` reason, else `dead_dep`.
pub fn held_blocked(rec: &JobRecord, get: Getter) -> Option<String> {
    rec.str("blocked").filter(|s| !s.is_empty()).map(String::from).or_else(|| dead_dep(rec, get))
}

/// A getter that reads the record from disk (None when it is gone or unreadable).
/// A getter cannot return an error, so a record that exists but cannot be read is logged and counted as gone.
pub fn disk_getter(ctx: &Ctx) -> impl Fn(&str) -> Option<JobRecord> + '_ {
    move |id| match ctx.state.read_job_opt(id) {
        Ok(r) => r,
        Err(e) => {
            crate::core::fallback::used("job record read", e, "the record counted as gone");
            None
        }
    }
}

fn set_blocked(ctx: &Ctx, id: &str, why: &str) -> Res<()> {
    let g = ctx.state.lock_db()?;
    let Some(mut rec) = ctx.state.read_job_opt(id)? else { return Ok(()) };
    if rec.state() == "held" {
        rec.set("blocked", why);
        rec.set("blocked_t", when::now());
        ctx.state.write_job(&g, &mut rec)?;
    }
    Ok(())
}

/// The start checks a person can wave through: `--force-mem`, and `--force-disk` (for the named job only).
#[derive(Debug, Default, Clone, Copy)]
pub struct Force {
    pub mem: bool,
    pub disk: bool,
}

/// Start a held job and the held jobs it waits for. `(ok, message)`: all of them are checked first, and nothing starts if any
/// check fails (that job then shows `blocked`).
pub fn start_job(ctx: &Ctx, id: &str, by: &str, force: Force) -> Res<(bool, String)> {
    start_job_for(ctx, id, by, force, false)
}

/// [`start_job`]; `page` words a refusal for the dashboard (no command-line flag to name).
pub fn start_job_for(ctx: &Ctx, id: &str, by: &str, force: Force, page: bool) -> Res<(bool, String)> {
    start_inner(ctx, id, by, force, Asked { page, auto: false, desk: false })
}

/// The start of a desk command (a held job filed with `--desk`): only the user's tap on its card calls this. Every other start refuses
/// such a job.
pub fn start_job_desk(ctx: &Ctx, id: &str, by: &str) -> Res<(bool, String)> {
    start_inner(ctx, id, by, Force::default(), Asked { page: true, auto: false, desk: true })
}

/// Who asks for a start.
#[derive(Clone, Copy)]
struct Asked {
    /// The dashboard: a refusal names no command-line flag.
    page: bool,
    /// The idle runner.
    auto: bool,
    /// The user's tap on a desk command's card.
    desk: bool,
}

/// The idle runner's start: no memory check up front (each runner waits for memory itself) and every started record gets
/// `auto_started`, so its own load does not count as the PC being busy.
pub fn start_job_auto(ctx: &Ctx, id: &str, by: &str) -> Res<(bool, String)> {
    start_inner(ctx, id, by, Force::default(), Asked { page: false, auto: true, desk: false })
}

fn start_inner(ctx: &Ctx, id: &str, by: &str, force: Force, asked: Asked) -> Res<(bool, String)> {
    let Asked { page, auto, desk } = asked;
    let force_mem = force.mem;
    let Some(rec) = ctx.state.read_job_opt(id)? else { return Ok((false, format!("no such job {id}"))) };
    if rec.state() != "held" {
        return Ok((false, if rec.is_live() { format!("{id} already started ({})", rec.state()) } else { format!("{id} is {}, not held", rec.state()) }));
    }
    // an unreadable dependency (not a missing one) stops the start with its cause
    let unreadable: std::cell::RefCell<Option<Error>> = Default::default();
    let get = |d: &str| match ctx.state.read_job_opt(d) {
        Ok(r) => r,
        Err(e) => {
            unreadable.borrow_mut().get_or_insert(e);
            None
        }
    };
    let (mut chain, bad) = walk_chain(&rec, &get);
    if let Some(e) = unreadable.into_inner() {
        return Err(e.into());
    }
    chain.push(rec.clone());
    for r in &chain {
        r.after()?; // a malformed `after` must not start a job that then waits for nothing
    }
    // a desk command starts only by the user's tap on its card; and that tap starts the one job the card showed, nothing it waits for
    if let Some(d) = chain.iter().find(|r| r.contains(crate::cmdcard::desk::KEY)).filter(|_| !desk) {
        return Ok((false, format!("{} is a desk command: only the user's tap on its card (the dashboard's At the desk view) starts it", d.id())));
    }
    if desk && (chain.len() != 1 || !rec.contains(crate::cmdcard::desk::KEY)) {
        return Ok((false, format!("{id} is no desk command that can start alone")));
    }
    if let Some(b) = bad {
        return Ok((
            false,
            match b {
                Bad::Gone(d) => format!("dependency {d} no longer exists"),
                Bad::Cycle(d, j) => format!("dependency {d} waits in a circle with {}", j.id()),
                Bad::State(d, dep) => format!("dependency {d} {}", dep.state()),
            },
        ));
    }
    if chain.iter().any(|r| r.bool("score") == Some(true)) {
        if let Some(why) = scoring_inside_job(ctx)? {
            return Ok((false, why));
        }
    }
    let be = ctx.be()?;
    let disks = if chain.iter().any(|r| r.f64("disk").is_some_and(|d| d != 0.0)) { Some(preflight::read_disks(&ctx.cfg)?) } else { None };
    // searched again now: folders made since the job was registered are hidden too
    let mut hidden: HashMap<String, Option<lockout::Found>> = HashMap::new();
    for r in &chain {
        let why = if ctx.state.env_path(r.id()).exists() {
            None
        } else {
            Some("its saved environment file is missing (use Run again to make a fresh copy)".to_string())
        };
        // a cluster job registered before environments were per lock would reinstall the shared one under running jobs
        // the disk floor first: nothing else matters while the disk is full
        let floor = if force.disk && r.id() == id { None } else { diskfloor::low_for(&ctx.cfg, r)? };
        let why = why.or_else(|| floor.as_ref().map(|low| if page { low.page() } else { low.why() }));
        let why = why.or_else(|| {
            let old = r.str("on").is_some() && r.str("reattach_of").is_none() && r.str("cmd").is_some_and(crate::run::on::reinstalls);
            old.then(|| "registered before environments were per pixi.lock: its command can reinstall an environment other jobs run from; submit it again with job run".to_string())
        });
        let why = match why {
            Some(w) => Some(w),
            None => review::blocks_start(r).map_err(Error::Record)?,
        };
        let why = match why {
            Some(w) => Some(w),
            None => {
                // `--force-disk` given now counts for this job's own `--disk` check too
                let mut r = r.clone();
                if force.disk && r.id() == id {
                    r.set(diskfloor::FORCE_KEY, true);
                }
                preflight::preflight(&ctx.state, be, &r, disks.as_ref(), ctx.cfg.disk_floor, &ctx.home, memcheck::SizeRule::of(&ctx.cfg))?
            }
        };
        let why = match why {
            Some(w) => Some(w),
            None => {
                let cwd = r.str("cwd").ok_or_else(|| Error::Record(format!("{}: record has no `cwd`", r.id())))?;
                match lockout_of(ctx, Path::new(cwd), r.bool("score") == Some(true), r.bool(lockout::ALLOWED) == Some(true))? {
                    Ok(found) => {
                        hidden.insert(r.id().to_string(), found);
                        None
                    }
                    Err(refused) => Some(refused),
                }
            }
        };
        if let Some(mut why) = why {
            set_blocked(ctx, r.id(), &why)?;
            if !page && floor.as_ref().is_some_and(|low| low.why() == why) {
                why = format!("refused: {why}.");
            }
            // fallback: a record with no name is shown by its ID, as Python
            let name = r.str("name").filter(|n| !n.is_empty()).unwrap_or_else(|| r.id());
            return Ok((false, if r.id() == id { why } else { format!("{name} (needed first): {why}") }));
        }
    }
    if !force_mem && !auto {
        let jobs = ctx.jobs()?;
        let reading = memcheck::reading(be, &jobs)?;
        let mut admitted: u64 = 0;
        for r in &chain {
            let mut at_once = r.bool("gpu") != Some(true);
            for d in after_of(r) {
                if at_once && ctx.state.read_job_opt(&d)?.is_none_or(|x| x.state() != "done") {
                    at_once = false;
                }
            }
            if !at_once {
                continue;
            }
            let (bytes, sized, source) = memcheck::need_from(r, &jobs, memcheck::SizeRule::of(&ctx.cfg), reading.ceiling());
            let need = (bytes, sized);
            let kept = memcheck::kept(&jobs, r.id(), when::now(), &|cg| crate::run::cgroup::held_or_gone(cg, be.cgroup_held(cg))).plus(memcheck::Reservation(admitted));
            if let Some(mut why) = memcheck::problem(r, &reading, &need, kept) {
                if r.id() != id {
                    // fallback: a record with no name is shown by its ID, as Python
                    let name = r.str("name").filter(|n| !n.is_empty()).unwrap_or_else(|| r.id());
                    why = format!("{name} (needed first): {why}");
                }
                memlog::decision(&ctx.state, memlog::Limits::of(&ctx.cfg), be, &jobs, &reading, r, (bytes, source), Some(r.id()), memlog::Outcome::Refused, memlog::Via::Start, None);
                ctx.state.log_refusal("start", r.str("project"), Some(r.id()), &why);
                return Ok((
                    false,
                    if page { format!("{why}; try again later") } else { format!("refused: {why}. Retry later, or start anyway with --force-mem.") },
                ));
            }
            admitted += need.0 .0;
        }
    }
    let (now, bid) = (when::now(), platform::boot_id()?);
    let mut flipped: Vec<JobRecord> = Vec::new();
    {
        let g = ctx.state.lock_db()?;
        let mut cur: HashMap<String, JobRecord> = HashMap::new();
        for r in &chain {
            match ctx.state.read_job_opt(r.id())? {
                Some(c) => {
                    cur.insert(r.id().to_string(), c);
                }
                None => return Ok((false, format!("{id} changed while starting; try again"))), // the record vanished
            }
        }
        if cur[id].state() != "held" {
            return Ok((false, format!("{id} already started")));
        }
        if chain.iter().any(|r| after_of(&cur[r.id()]) != after_of(r)) {
            return Ok((false, format!("{id} changed while starting; try again"))); // a `job repoint` came in between
        }
        for c in cur.values() {
            if !c.is_live() && !matches!(c.state(), "held" | "done") {
                return Ok((false, format!("dependency {} {}", c.id(), c.state())));
            }
        }
        for r in &chain {
            let mut c = cur.remove(r.id()).expect("read above");
            if c.state() == "held" {
                c.set("state", "starting");
                c.set("launched", now);
                stamp(&mut c, be);
                c.set("start_by", by);
                c.set("boot_id", bid.clone());
                if auto {
                    c.set("auto_started", true);
                } else {
                    // a start by hand is the user's: no rule for a start without their OK holds it
                    c.remove("auto_started");
                }
                if force_mem {
                    c.set("force_mem", true);
                }
                if force.disk && c.id() == id {
                    c.set(diskfloor::FORCE_KEY, true);
                }
                c.remove("blocked");
                // what registration found is replaced; a scoring job, or no rule configured, records nothing
                c.remove(lockout::HIDDEN);
                c.remove(lockout::NOTE_KEY);
                // fallback: nothing was found to record for a scoring job or with no rule
                if let Some(found) = hidden.remove(c.id()).flatten() {
                    c.set(lockout::HIDDEN, json!(found.folders));
                    if let Some(note) = found.note {
                        c.set(lockout::NOTE_KEY, note);
                    }
                }
                ctx.state.write_job(&g, &mut c)?;
                flipped.push(c);
            }
        }
    }
    let mut errors = Vec::new();
    for c in &flipped {
        if let Err(e) = launch(&ctx.state, be, c) {
            errors.push(e.to_string());
        }
    }
    if !errors.is_empty() {
        return Ok((false, errors.join("; ")));
    }
    let n = flipped.len().saturating_sub(1);
    Ok((true, format!("started {id}{}", if n > 0 { format!(" and the {n} held job{} it waits for", if n > 1 { "s" } else { "" }) } else { String::new() })))
}

/// A held job that will never run: state `cancelled`, environment file deleted.
pub fn cancel_job(ctx: &Ctx, id: &str, by: &str) -> Res<(bool, String)> {
    let g = ctx.state.lock_db()?;
    let mut rec = ctx.state.read_job(id)?;
    if rec.state() != "held" {
        return Ok((false, format!("{id} is {}, not held", rec.state())));
    }
    rec.set("state", "cancelled");
    rec.set("ended", when::now());
    rec.set("note", format!("cancelled before it started from {by}"));
    rec.set("stopped_by", by);
    rec.remove("blocked");
    ctx.state.write_job(&g, &mut rec)?;
    drop(g);
    crate::core::state::remove_file(&ctx.state.env_path(id))?;
    Ok((true, format!("{id} cancelled")))
}

/// Replace the `--after` list of held job `id` with `after` (empty: it waits for nothing). On a refusal nothing is changed.
pub fn repoint_job(ctx: &Ctx, id: &str, after: &[String]) -> Res<(bool, String)> {
    let g = ctx.state.lock_db()?;
    let Some(mut rec) = ctx.state.read_job_opt(id)? else { return Ok((false, format!("no such job {id}"))) };
    if rec.state() != "held" {
        return Ok((false, format!("{id} is {}, not held: only a held job can be repointed", rec.state())));
    }
    let mut new: Vec<String> = Vec::new();
    for d in after {
        if !new.contains(d) {
            new.push(d.clone());
        }
    }
    let get = disk_getter(ctx);
    let mut deps: HashMap<String, JobRecord> = HashMap::new();
    for d in &new {
        if d == id {
            return Ok((false, format!("{id} cannot wait for itself")));
        }
        let Some(dep) = get(d) else { return Ok((false, format!("no such job {d}"))) };
        deps.insert(d.clone(), dep);
    }
    // does anything that has not ended, starting at record j, wait (through any chain) for `id`?
    fn reaches(j: &JobRecord, id: &str, seen: &mut HashSet<String>, get: Getter) -> bool {
        for d in after_of(j) {
            if d == id {
                return true;
            }
            if seen.insert(d.clone()) {
                if let Some(x) = get(&d) {
                    if (x.state() == "held" || x.is_live()) && reaches(&x, id, seen, get) {
                        return true;
                    }
                }
            }
        }
        false
    }
    for d in &new {
        let dep = &deps[d];
        if d == id || reaches(dep, id, &mut HashSet::new(), &get) {
            return Ok((false, format!("{id} would wait for itself through {} ({d}): a cycle", purpose(dep))));
        }
        if !dep.is_live() && !matches!(dep.state(), "held" | "done") {
            return Ok((false, format!("{d} ({}) is {}: a job cannot wait for it", purpose(dep), dep.state())));
        }
        if dep.state() == "held" {
            if let Some(bad) = dead_dep(dep, &get) {
                return Ok((false, format!("{d} ({}) is dead: it {bad}", purpose(dep))));
            }
        }
    }
    let old: Vec<(String, Option<JobRecord>)> = after_of(&rec).into_iter().map(|d| (d.clone(), get(&d))).collect();
    rec.set("after", Value::Array(new.iter().map(|d| json!(d)).collect()));
    ctx.state.write_job(&g, &mut rec)?;
    let say = |items: Vec<(String, Option<JobRecord>)>| {
        let s: Vec<String> = items
            .into_iter()
            .map(|(d, r)| match r {
                Some(r) => format!("{} ({d})", purpose(&r)),
                None => format!("a run whose record is gone ({d})"),
            })
            .collect();
        if s.is_empty() {
            "nothing".to_string()
        } else {
            s.join(", ")
        }
    };
    let now_items: Vec<(String, Option<JobRecord>)> = new.iter().map(|d| (d.clone(), Some(deps[d].clone()))).collect();
    Ok((true, format!("{id} ({}) repointed: waited for {}; now waits for {}", purpose(&rec), say(old), say(now_items))))
}

/// What the new job of [`again_job`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    /// The work again: registered like a `job run`, so a run over 2 hours goes through the review gate.
    Rerun,
    /// A follower of the run on the machine (`job reattach`): it starts no new work.
    Follow,
}

/// A new held job (new id, `again_of`) with the same request as an ended, lost or held job. `(ok, id or reason)`. A failed,
/// stopped or lost dependency is replaced by its newest re-run; with no re-run it is dropped, and `notes` gets a line.
pub fn again_job(ctx: &Ctx, id: &str, again: Again, notes: &mut Vec<String>) -> Res<(bool, String)> {
    let Some(src) = ctx.state.read_job_opt(id)? else { return Ok((false, format!("no such job {id}"))) };
    if src.is_live() {
        return Ok((false, format!("{id} is still {}", src.state())));
    }
    // a second copy beside a run that did start would be two runs: say how to look, and go on
    if again == Again::Rerun && src.str("note").is_some_and(|n| n.contains(crate::run::linklost::START_NOT_KNOWN)) {
        // fallback: a follower's run has the ID of the job it followed; a cluster job's record has `on`
        let (run, on) = (src.str("reattach_of").unwrap_or(id), src.str("on").unwrap_or("?"));
        notes.push(format!("warning: whether {id} started on {on} is not known; check there first: grep -lzsxF JOB_RUN_ID={run} /proc/[0-9]*/environ (a line: it is still running; job reattach {id} follows it)"));
    }
    if src.bool("score") == Some(true) {
        if let Some(why) = scoring_inside_job(ctx)? {
            return Ok((false, why));
        }
    }
    // a record written before `job run` checked --mem may hold a limit no job can start under
    if let Some(m) = src.str("mem_limit").filter(|m| !m.is_empty()) {
        if let Err(e) = JobMem::parse(m) {
            return Ok((false, format!("{id} cannot run again: {e} (submit it with job run)")));
        }
    }
    let new = when::new_job_id()?;
    let mut rec = JobRecord::from_value(json!({"id": "x", "state": "held"}))?;
    rec.remove("id");
    rec.remove("state");
    for k in AGAIN_KEYS {
        if let Some(v) = src.get(k) {
            rec.set(k, v.clone());
        }
    }
    // a follower of a cluster run (`job reattach`) is run again as the job it followed: a fresh run, not another follower
    if let (Some(run), Some(cmd)) = (src.str("reattach_of"), src.str("cmd")) {
        let Some(fresh) = crate::run::on::unfollow(cmd, run) else {
            return Ok((false, format!("{id} follows the run of {run}, but its command does not name that run once")));
        };
        rec.set("cmd", fresh);
    }
    let long = src.str("eta").and_then(when::eta_seconds).is_some_and(|s| s > review::LONG.as_secs_f64());
    if again == Again::Rerun && long {
        // whatever the old record held, the review is checked again, as for `job run`
        let want = "a run over 2 hours needs a checked review: submit it with job run --review AGENT_ID";
        let Some(agent) = src.get("review").and_then(|v| v["agent"].as_str()) else { return Ok((false, format!("{id} cannot run again: {want}"))) };
        let on = src.str("on").is_some_and(|o| !o.is_empty());
        // an --on job's `cmd` is the ssh call; the command the user gave is `run_cmd`
        let cmd = src.str(if on { "run_cmd" } else { "cmd" }).ok_or_else(|| Error::Record(format!("{id}: no command in its record")))?;
        let cwd = src.str("cwd").ok_or_else(|| Error::Record(format!("{id}: no folder in its record")))?;
        // fallback: a record with no step serves none
        let step = src.str("step").unwrap_or("none");
        let asked = Submitted { cmd, cwd: Path::new(cwd), step, commit: src.str("code").filter(|_| on), session: src.str("session").map(String::from) };
        match gated_review(ctx, agent, &asked) {
            Ok(r) => rec.set("review", serde_json::to_value(r).map_err(|e| Fail::Msg(format!("job again: cannot store the review: {e}")))?),
            Err(why) => return Ok((false, format!("{id} cannot run again: {why} ({want})"))),
        }
        rec.set(review::GATED, true);
    }
    let all = ctx.jobs()?;
    let mut after: Vec<String> = Vec::new();
    for d in after_of(&src) {
        let Some(dr) = ctx.state.read_job_opt(&d)? else { continue }; // pruned: only finished jobs are pruned
        let ds = dr.state().to_string();
        if ds == "done" {
            continue;
        }
        let mut d = d;
        if JobState::ended_nonzero(&ds) || matches!(ds.as_str(), "stopped" | "lost") {
            let mut reruns: Vec<&JobRecord> =
                all.iter().filter(|r| r.str("again_of") == Some(d.as_str()) && (matches!(r.state(), "held" | "done") || r.is_live())).collect();
            reruns.sort_by(|a, b| a.submitted().total_cmp(&b.submitted()));
            let Some(last) = reruns.last() else {
                notes.push(format!("dependency {d} {ds} and was not re-run"));
                continue;
            };
            if last.state() == "done" {
                continue;
            }
            d = last.id().to_string();
        }
        after.push(d);
    }
    let hook = ensure_pyhook(&ctx.state)?;
    let env = match ctx.state.read_env(id) {
        Ok(e) => e.into_iter().map(|(k, v)| (k, Value::String(v))).collect::<serde_json::Map<_, _>>(),
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            // an ended job's environment is deleted: build a fresh one
            let threads = match rec.get("threads").and_then(Value::as_u64).filter(|t| *t > 0) {
                // a job on another machine keeps the threads of that machine
                Some(t) if rec.str("on").is_some_and(|m| !m.is_empty()) => t as u32,
                Some(t) => match platform::lowered_for_host(t, ctx.cfg.host_reserve)? {
                    Some(max) => {
                        notes.push(format!("{t} threads lowered to {max}: {} are kept for the host", ctx.cfg.host_reserve.0));
                        rec.set("threads", max);
                        max
                    }
                    None => t as u32,
                },
                None => platform::default_threads(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?,
            };
            // fallback: a record with no project shows an empty project, as Python
            make_env(std::env::vars(), &new, rec.str("project").unwrap_or(""), threads, &ctx.home, &hook, std::path::Path::new("/run/WSL/1_interop").exists())
        }
        Err(e) => return Err(e.into()),
    };
    let mut env = scrub_env(&env);
    env.insert("JOB_ID".into(), Value::String(new.clone()));
    rec.set("id", new.clone());
    rec.set("after", Value::Array(after.iter().map(|d| json!(d)).collect()));
    rec.set("state", "held");
    rec.set("submitted", when::now());
    rec.set("again_of", id);
    rec.set("log", ctx.state.log_path(&new).display().to_string());
    // fallback: a record with no project shows an empty project, as Python
    let project = rec.str("project").unwrap_or("").to_string();
    rec.set("slice", ctx.slice_for(&project));
    stamp(&mut rec, ctx.be()?);
    // the code as it is now; the runner reads it again when the command starts
    let cwd = rec.str("cwd").ok_or_else(|| Error::Record(format!("{id}: record has no `cwd`")))?;
    let code = CodeState::of_job(rec.str("code"), Path::new(cwd), env.get("PATH").and_then(Value::as_str));
    if let Some(warning) = code.warning() {
        eprintln!("{warning}");
    }
    code.write(&mut rec);
    ctx.state.write_env(&new, &env)?;
    let g = ctx.state.lock_db()?;
    ctx.state.write_job(&g, &mut rec)?;
    Ok((true, new))
}

/// A dependency that can never finish: its id, and its record unless that is gone.
pub type DeadDep = (String, Option<JobRecord>);

/// The runs `rec` waits for itself that can never finish: ended without being done (with the record), or gone (None). A held
/// run that is blocked through its own dependencies is not one: its own card has the buttons.
pub fn dead_direct(rec: &JobRecord, get: Getter) -> Vec<DeadDep> {
    after_of(rec)
        .into_iter()
        .filter_map(|d| match get(&d) {
            None => Some((d, None)),
            Some(x) if !x.is_live() && !matches!(x.state(), "held" | "done") => Some((d, Some(x))),
            Some(_) => None,
        })
        .collect()
}

/// The newest run made from `id` by `job again` that can still be waited for.
fn usable_rerun<'a>(all: &'a [JobRecord], id: &str) -> Option<&'a JobRecord> {
    all.iter()
        .filter(|r| r.str("again_of") == Some(id) && (matches!(r.state(), "held" | "done") || r.is_live()))
        .max_by(|a, b| a.submitted().total_cmp(&b.submitted()))
}

/// The job `id` in one of `states` and the direct dependencies that can never finish, or why there is nothing to do.
fn blocked_job(ctx: &Ctx, id: &str, states: &[&str]) -> Res<Result<(JobRecord, Vec<DeadDep>), String>> {
    let Some(rec) = ctx.state.read_job_opt(id)? else { return Ok(Err(format!("no such job {id}"))) };
    if !states.contains(&rec.state()) {
        return Ok(Err(format!("{} is {}, not {}", purpose(&rec), rec.state(), states.join(" or "))));
    }
    let dead = dead_direct(&rec, &disk_getter(ctx));
    if dead.is_empty() {
        return Ok(Err(format!("{} waits for no run that ended without finishing", purpose(&rec))));
    }
    Ok(Ok((rec, dead)))
}

/// What [`rerun_then`] did.
pub struct Rerun {
    pub ok: bool,
    pub msg: String,
    /// The new runs of the failed dependencies, in the order of the job's `--after` list.
    pub reruns: Vec<String>,
    /// The job that runs after them: the held job itself, or the new copy of a skipped one.
    pub job: String,
}

/// Run again each failed run that job `id` waits for, make `id` wait for the new runs (`job again`, `job repoint`), and start
/// them all (`job start`). A skipped job (its dependency failed while it waited) is run again too, as a new copy. A rerun that
/// already exists is used, never a second one.
pub fn rerun_then(ctx: &Ctx, id: &str, by: &str) -> Res<Rerun> {
    let no = |msg: String, reruns: Vec<String>| Ok(Rerun { ok: false, msg, reruns, job: id.to_string() });
    let (rec, dead) = match blocked_job(ctx, id, &["held", "skipped"])? {
        Ok(x) => x,
        Err(why) => return no(why, vec![]),
    };
    let skipped = rec.state() == "skipped";
    let all = ctx.jobs()?;
    if let Some(r) = usable_rerun(&all, id).filter(|r| skipped && r.state() != "held") {
        return no(format!("{} was already run again ({})", purpose(&rec), r.state()), vec![]);
    }
    let get = disk_getter(ctx);
    // every refusal that can be seen is given before any copy is made
    for (d, dr) in &dead {
        let Some(dr) = dr else { return no(format!("the record of run {d} is gone, so it cannot be run again"), vec![]) };
        if usable_rerun(&all, d).is_some() {
            continue;
        }
        if dr.str("note").is_some_and(|n| n.contains(crate::run::linklost::START_NOT_KNOWN)) {
            return no(format!("whether {} started on its machine is not known: check there first, a second copy could run twice", purpose(dr)), vec![]);
        }
        if let Some((x, state)) = dead_direct(dr, &get).into_iter().find(|(x, _)| usable_rerun(&all, x).is_none()).map(|(x, r)| match r {
            Some(r) => (purpose(&r), r.state().to_string()),
            None => (x, "gone".into()),
        }) {
            return no(format!("{} waits for {x}, which {}: run that one again first", purpose(dr), if state == "failed" { "failed".to_string() } else { format!("is {state}") }), vec![]);
        }
    }
    let mut after = after_of(&rec);
    let (mut reruns, mut notes, mut names) = (Vec::new(), Vec::new(), Vec::new());
    for (d, dr) in &dead {
        let new = match usable_rerun(&all, d) {
            Some(r) => r.id().to_string(),
            None => {
                let (ok, msg) = again_job(ctx, d, Again::Rerun, &mut notes)?;
                if !ok {
                    return no(msg, reruns);
                }
                msg
            }
        };
        after.iter_mut().filter(|x| *x == d).for_each(|x| *x = new.clone());
        names.push(purpose(dr.as_ref().expect("checked above")));
        reruns.push(new);
    }
    // a skipped job's copy takes the new runs up by itself (`job again` follows `again_of`); a held job is repointed
    let job = if skipped {
        match usable_rerun(&all, id) {
            Some(r) => r.id().to_string(),
            None => {
                let (ok, msg) = again_job(ctx, id, Again::Rerun, &mut notes)?;
                if !ok {
                    return no(msg, reruns);
                }
                msg
            }
        }
    } else {
        let (ok, msg) = repoint_job(ctx, id, &after)?;
        if !ok {
            return no(msg, reruns);
        }
        id.to_string()
    };
    let (ok, msg) = start_job_for(ctx, &job, by, Force::default(), true)?;
    let names = names.join(", ");
    let mut text = if ok {
        format!("Started: {names} is running again, and {} runs after it", purpose(&rec))
    } else {
        format!("Not started: {msg}. {} now waits for the new copy of {names}", purpose(&rec))
    };
    for n in notes {
        text.push_str(&format!("; {n}"));
    }
    Ok(Rerun { ok, msg: text, reruns, job })
}

/// Take the runs that can never finish out of held job `id`'s `--after` list (`job repoint`) and start it (`job start`).
pub fn without_dead(ctx: &Ctx, id: &str, by: &str) -> Res<(bool, String)> {
    let (rec, dead) = match blocked_job(ctx, id, &["held"])? {
        Ok(x) => x,
        Err(why) => return Ok((false, why)),
    };
    let keep: Vec<String> = after_of(&rec).into_iter().filter(|d| !dead.iter().any(|(x, _)| x == d)).collect();
    // fallback: a run whose record is gone has no name; it is named by its ID
    let names = dead.iter().map(|(d, r)| r.as_ref().map_or_else(|| format!("run {d}"), purpose)).collect::<Vec<_>>().join(", ");
    let (ok, msg) = repoint_job(ctx, id, &keep)?;
    if !ok {
        return Ok((false, msg));
    }
    let (ok, msg) = start_job_for(ctx, id, by, Force::default(), true)?;
    Ok((ok, if ok { format!("Started without {names}") } else { format!("Not started: {msg}. {} no longer waits for {names}", purpose(&rec)) }))
}

/// Set a held job's `needs_ok` flag. `(ok, message)`.
pub fn set_needs_ok(ctx: &Ctx, id: &str, value: bool) -> Res<(bool, String)> {
    // `hold-ok` lets the idle runner start the job by itself
    if !value && ctx.state.read_job_opt(id)?.is_some_and(|r| r.bool("score") == Some(true)) {
        if let Some(why) = scoring_inside_job(ctx)? {
            return Ok((false, why));
        }
    }
    let g = ctx.state.lock_db()?;
    let Some(mut rec) = ctx.state.read_job_opt(id)? else { return Ok((false, format!("no such job {id}"))) };
    if rec.state() != "held" {
        return Ok((false, format!("{id} is {}, not held", rec.state())));
    }
    if !value && uses_shared_gpu(&rec) {
        return Ok((false, format!("{id} uses a shared machine's GPU: a GPU run on a shared machine starts only with your OK")));
    }
    if !value && rec.contains(crate::cmdcard::desk::KEY) {
        return Ok((false, format!("{id} is a desk command: it starts only by your tap on its card")));
    }
    rec.set("needs_ok", value);
    ctx.state.write_job(&g, &mut rec)?;
    let when = if chained_gpu(&rec) { "when the run it waits for is done" } else { "when the PC is idle" };
    Ok((true, format!("{id} {}", if value { "needs your OK before it starts".to_string() } else { format!("may start by itself {when}") })))
}

/// The switch of the idle runner, `state/auto_held.json`.
pub struct AutoHeld {
    pub on: bool,
    pub by: Option<String>,
    pub t: Option<f64>,
    /// End of a "start now" window; only while the switch is on.
    pub rush_until: Option<f64>,
}

/// Read the switch. A missing file means off (never set); an unreadable file, bad JSON or a non-object is an error, so a damaged
/// file is never taken for "off" (and written back as "off" by a later `rush: false`).
pub fn auto_held_get(ctx: &Ctx) -> Res<AutoHeld> {
    let path = ctx.state.dir().join("auto_held.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        // fallback: a switch that was never set is off
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AutoHeld { on: false, by: None, t: None, rush_until: None }),
        Err(e) => return Err(Error::io("read", &path, e).into()),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| Error::Record(format!("{} is not JSON: {e}", path.display())))?;
    let Some(d) = v.as_object() else {
        return Err(Error::Record(format!("{} is not a JSON object", path.display())).into());
    };
    let on = d.get("on").and_then(Value::as_bool) == Some(true);
    Ok(AutoHeld {
        on,
        by: d.get("by").and_then(Value::as_str).map(String::from),
        t: d.get("t").and_then(Value::as_f64),
        rush_until: d.get("rush_until").and_then(Value::as_f64).filter(|_| on),
    })
}

/// Write the switch. Every write without `rush_until` ends a "start now" window. Returns what was written.
pub fn auto_held_set(ctx: &Ctx, on: bool, by: &str) -> Res<Value> {
    auto_held_set_rush(ctx, on, by, None)
}

pub fn auto_held_set_rush(ctx: &Ctx, on: bool, by: &str, rush_until: Option<f64>) -> Res<Value> {
    let mut d = serde_json::Map::new();
    d.insert("on".into(), json!(on));
    d.insert("by".into(), json!(by));
    d.insert("t".into(), json!(when::now()));
    if let (true, Some(r)) = (on, rush_until) {
        d.insert("rush_until".into(), json!(r));
    }
    let d = Value::Object(d);
    let text = serde_json::to_string(&d).expect("a JSON object always serialises");
    write_atomic(&ctx.state.dir().join("auto_held.json"), text.as_bytes(), Mode::Default)?;
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    #[test]
    fn needs_ok_rules() {
        assert!(needs_ok(&rec(r#"{"id":"a","state":"held"}"#))); // no field: counts as needing the OK
        assert!(needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":true}"#)));
        assert!(!needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":false}"#)));
        assert!(!needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":false,"gpu":true}"#)), "this PC's GPU may start by itself");
        assert!(needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":true,"gpu":true}"#)));
        assert!(needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":false,"gpu":true,"on":"m"}"#)), "a shared machine's GPU needs the OK");
        assert!(needs_ok(&rec(r#"{"id":"a","state":"held","needs_ok":false,"on_gpu":true}"#)), "a machine's GPU needs the OK too");
    }

    fn world(items: &[&str]) -> impl Fn(&str) -> Option<JobRecord> {
        let m: HashMap<String, JobRecord> = items.iter().map(|s| rec(s)).map(|r| (r.id().to_string(), r)).collect();
        move |id| m.get(id).cloned()
    }

    #[test]
    fn only_a_direct_dependency_that_ended_short_of_done_or_is_gone_is_dead() {
        let get = world(&[
            r#"{"id":"f","state":"failed"}"#,
            r#"{"id":"s","state":"stopped"}"#,
            r#"{"id":"d","state":"done"}"#,
            r#"{"id":"r","state":"running"}"#,
            r#"{"id":"h","state":"held","after":["f"]}"#,
        ]);
        let j = rec(r#"{"id":"x","state":"held","after":["f","d","r","h","s","gone"]}"#);
        assert_eq!(dead_direct(&j, &get).iter().map(|(d, r)| (d.as_str(), r.is_some())).collect::<Vec<_>>(), [("f", true), ("s", true), ("gone", false)]);
    }

    #[test]
    fn chain_order_and_problems() {
        let get = world(&[
            r#"{"id":"a","state":"held","after":["b"]}"#,
            r#"{"id":"b","state":"held","after":["c"]}"#,
            r#"{"id":"c","state":"done"}"#,
            r#"{"id":"x","state":"held","after":["d"]}"#,
            r#"{"id":"d","state":"failed","why":"fit"}"#,
            r#"{"id":"y","state":"held","after":["gone"]}"#,
            r#"{"id":"p","state":"held","after":["q"]}"#,
            r#"{"id":"q","state":"held","after":["p"]}"#,
        ]);
        let (order, bad) = walk_chain(&get("a").unwrap(), &get);
        assert_eq!(order.iter().map(|r| r.id()).collect::<Vec<_>>(), ["b"]);
        assert!(bad.is_none());
        assert_eq!(dead_dep(&get("x").unwrap(), &get).unwrap(), "waits for a run that failed: fit");
        assert_eq!(dead_dep(&get("y").unwrap(), &get).unwrap(), "waits for a run whose record is gone");
        assert!(dead_dep(&get("p").unwrap(), &get).unwrap().starts_with("waits in a circle with"));
        assert_eq!(held_blocked(&rec(r#"{"id":"z","state":"held","blocked":"no disk"}"#), &get).unwrap(), "no disk");
    }
}
