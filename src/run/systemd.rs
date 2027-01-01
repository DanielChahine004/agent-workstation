//! The `Systemd` back-end: one transient user unit per job, started with `systemd-run --user`.

use super::memcheck::HeldBytes;
use super::backend::{Backend, JobStats, LaunchError, OomSnapshot, StartFailure};
use super::proc;
use super::survivors::{self, Survivor};
use super::{cgroup, lockout, oom};
use crate::core::units::CpuPct;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::{guard_unit, State};
use crate::core::{userbus, Error, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Name of the jobs slice a project slice belongs to: `jobs-proj.slice` -> `jobs.slice`, `jobrs-test.slice` -> `jobrs.slice`
/// (systemd nests `a-b.slice` under `a.slice`).
pub fn jobs_slice_of(slice: &str) -> Result<String> {
    let stem = slice
        .strip_suffix(".slice")
        .ok_or_else(|| Error::Record(format!("slice {slice:?} does not end in .slice")))?;
    match stem.split_once('-') {
        Some((top, _)) if !top.is_empty() => Ok(format!("{top}.slice")),
        _ => Err(Error::Record(format!("slice {slice:?} is not a project slice (no `-`)"))),
    }
}

#[derive(Debug, Clone)]
pub struct Systemd {
    config: Config,
    state: State,
    /// Path written to `JOB_CONFIG` of each unit.
    config_path: PathBuf,
    /// The binary the unit runs as `<exe> _exec ID`.
    exe: PathBuf,
    /// Unit name is `<unit_prefix><id>.service`. `job-` in production; tests use `jobrs-test-`.
    unit_prefix: String,
    /// The slice that holds every project slice, e.g. `jobs.slice`.
    jobs_slice: String,
    /// Config variables set in the caller's environment (`config::env_overrides`), passed on to every unit.
    config_env: Vec<(String, String)>,
    /// Test runs only: the test jobs slice has no limit by design, so reading the cap from the config is no fallback to log.
    unlimited_slice_by_design: bool,
    /// Test runs only: `MemoryMax` of every unit, whatever the record says (the live PC's safety rule).
    memory_max_override: Option<String>,
}

impl Systemd {
    pub fn new(config: Config, config_path: PathBuf, exe: PathBuf, unit_prefix: &str, jobs_slice: &str) -> Self {
        let state = config.state();
        Systemd { config, state, config_path, exe, unit_prefix: unit_prefix.to_string(), jobs_slice: jobs_slice.to_string(), config_env: vec![], unlimited_slice_by_design: false, memory_max_override: None }
    }

    /// Pass these config variables (`name`, `value`) to every unit with `--setenv`.
    pub fn with_config_env(mut self, vars: Vec<(String, String)>) -> Self {
        self.config_env = vars;
        self
    }

    /// Give every unit this `MemoryMax` (and no swap) instead of the record's `--mem`: for test runs on a live machine.
    pub fn with_memory_max(mut self, max: &str) -> Self {
        self.memory_max_override = Some(max.to_string());
        self.unlimited_slice_by_design = true;
        self
    }

    pub fn unit(&self, id: &str) -> String {
        format!("{}{id}.service", self.unit_prefix)
    }

    fn systemctl(&self, args: &[&str], limit: Option<Duration>) -> Result<proc::Out> {
        proc::run(userbus::command("systemctl").arg("--user").args(args), limit)
    }

    /// The `systemd-run` arguments for a job (job.py:13362-13392, plus `JOB_CONFIG` and the resolved state folder).
    pub fn launch_args(&self, rec: &JobRecord) -> Result<Vec<String>> {
        let need = |k: &str| rec.str(k).ok_or_else(|| Error::Record(format!("{}: record has no `{k}`", rec.id())));
        let id = rec.id();
        let nice = match rec.get("nice") {
            None => 10,
            Some(v) => v.as_i64().ok_or_else(|| Error::Record(format!("{id}: `nice` is not an integer")))?,
        };
        let unit = format!("{}{id}", self.unit_prefix);
        let mut a: Vec<String> = vec![
            "--user".into(),
            "--quiet".into(),
            "--collect".into(),
            format!("--unit={unit}"),
            format!("--slice={}", need("slice")?),
            format!("--description=job {id} [{}] {}", need("project")?, need("name")?),
            "-p".into(),
            format!("Nice={nice}"),
            "-p".into(),
            "CPUWeight=100".into(),
            "-p".into(),
            "TimeoutStopSec=30".into(),
            // OOMPolicy=stop: once the kernel kills one process of the job, systemd stops the whole unit (the runner gets
            // SIGTERM, ends the command's process group and records "out of memory"). OOMPolicy=kill would SIGKILL the
            // runner too, so nothing would record the end.
            "-p".into(),
            "KillMode=mixed".into(),
            "-p".into(),
            "OOMPolicy=stop".into(),
            format!("--working-directory={}", need("cwd")?),
            format!("--setenv=JOB_CONFIG={}", self.config_path.display()),
            format!("--setenv=JOBS_STATE={}", self.state.dir().display()),
        ];
        for (k, v) in &self.config_env {
            if k != "JOB_CONFIG" && k != "JOBS_STATE" {
                a.push(format!("--setenv={k}={v}"));
            }
        }
        let mem = self.memory_max_override.as_deref().or_else(|| rec.str("mem_limit").filter(|m| !m.is_empty()));
        if let Some(m) = mem {
            a.extend(["-p".into(), format!("MemoryMax={m}"), "-p".into(), "MemorySwapMax=0".into()]);
        }
        for dir in lockout::hidden_from(rec)? {
            // the property takes a space-separated list with quoting, so each path is quoted
            a.extend(["-p".into(), format!("InaccessiblePaths=\"{}\"", dir.replace('\\', "\\\\").replace('"', "\\\""))]);
        }
        a.extend([self.exe.display().to_string(), "_exec".into(), id.to_string()]);
        Ok(a)
    }

    /// Stop the program with the missing item named unless this machine can run the `Systemd` back-end: systemd 246 or
    /// newer, cgroup v2, and `cpu` and `memory` delegated to the user manager.
    pub fn check_support() -> Result<()> {
        let v = proc::run(userbus::command("systemd-run").arg("--version"), Some(Duration::from_secs(10)))?;
        let bad = || Error::Other(format!("cannot read the systemd version from {:?}", v.stdout.lines().next()));
        let n: u32 = v.stdout.split_whitespace().nth(1).ok_or_else(bad)?.parse().map_err(|_| bad())?;
        if n < 246 {
            return Err(Error::Other(format!("systemd {n} is too old: the Systemd back-end needs 246 or newer")));
        }
        let ctl = Path::new(cgroup::ROOT).join("cgroup.controllers");
        if !ctl.exists() {
            return Err(Error::Other(format!("{} is missing: cgroup v2 is required", ctl.display())));
        }
        let m = proc::run(userbus::command("systemctl").args(["--user", "show", "-p", "ControlGroup", "--value", "--", "-.slice"]), Some(Duration::from_secs(10)))?;
        let cg = m.stdout.trim();
        if !m.succeeded() || cg.is_empty() {
            return Err(Error::Other(format!("cannot reach the user systemd manager: {}", m.stderr.trim())));
        }
        let sub = cgroup::dir(cg).join("cgroup.subtree_control");
        let text = std::fs::read_to_string(&sub).map_err(|e| Error::io("read", &sub, e))?;
        for c in ["cpu", "memory"] {
            if !text.split_whitespace().any(|x| x == c) {
                return Err(Error::Other(format!("`{c}` is not in {}: the user manager has no {c} controller", sub.display())));
            }
        }
        Ok(())
    }

    /// `(ControlGroup, MemoryMax)` of the jobs slice from systemd. A slice that is not active has an empty cgroup.
    fn jobs_slice_props(&self) -> Result<(Option<PathBuf>, Option<u64>)> {
        let o = self.systemctl(&["show", &self.jobs_slice, "-p", "ControlGroup", "-p", "MemoryMax"], Some(Duration::from_secs(10)))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("systemctl show {}: {}", self.jobs_slice, o.stderr.trim())));
        }
        parse_slice_props(&o.stdout, &self.jobs_slice)
    }
}

/// The cap when the jobs slice says `MemoryMax=infinity`: the configured `mem_cap`, else 75 % of RAM (design section 7;
/// Python's fixed 12 GiB is not used, other machines have other RAM). Each use is logged and counted.
fn unlimited_slice_cap(config: &Config, slice: &str) -> Result<u64> {
    let cap = config.mem_cap()?;
    let source = if config.mem_cap_set.is_some() { "the configured `mem_cap`" } else { "75 % of RAM" };
    // once per process: the memory guard asks every second
    crate::core::fallback::used_once(&format!("{slice} {source}"), "jobs memory cap", format!("{slice} has MemoryMax=infinity"), &format!("{} ({source})", oom::gb(cap)));
    Ok(cap)
}

/// Memory the jobs slice holds. A slice with no cgroup holds nothing (no job runs in it), unless `strict`: then it is an error.
fn slice_held(cg: Option<PathBuf>, slice: &str, strict: bool) -> Result<u64> {
    match cg {
        Some(d) => cgroup::held(&d),
        None if strict => Err(Error::Other(format!("{slice} has no cgroup, so its memory cannot be read"))),
        None => Ok(0), // the slice has no cgroup: no job runs in it
    }
}

fn parse_slice_props(text: &str, slice: &str) -> Result<(Option<PathBuf>, Option<u64>)> {
    let (mut cg, mut max) = (None, None);
    for line in text.lines() {
        match line.split_once('=') {
            Some(("ControlGroup", v)) if !v.is_empty() => cg = Some(cgroup::dir(v)),
            Some(("MemoryMax", "infinity")) => max = None,
            Some(("MemoryMax", v)) => {
                max = Some(v.parse().map_err(|_| Error::Other(format!("systemctl show {slice}: bad MemoryMax {v:?}")))?)
            }
            _ => {}
        }
    }
    Ok((cg, max))
}

/// `CPUQuotaPerSecUSec=` of `systemctl show`: `infinity` (no quota; a slice that does not exist says it too), or a time span of CPU time per second (`20s`, `1min 36s`, `500ms`).
fn parse_quota(text: &str, slice: &str) -> Result<Option<CpuPct>> {
    let bad = || Error::Other(format!("systemctl show {slice}: bad CPUQuotaPerSecUSec in {:?}", text.trim()));
    let v = text.trim().strip_prefix("CPUQuotaPerSecUSec=").ok_or_else(bad)?;
    if v == "infinity" {
        return Ok(None);
    }
    let mut usec = 0.0;
    for part in v.split_whitespace() {
        let at = part.find(|c: char| c.is_ascii_alphabetic()).ok_or_else(bad)?;
        let unit = match &part[at..] {
            "us" => 1.0,
            "ms" => 1e3,
            "s" => 1e6,
            "min" => 60e6,
            "h" => 3600e6,
            _ => return Err(bad()),
        };
        usec += part[..at].parse::<f64>().map_err(|_| bad())? * unit;
    }
    if usec <= 0.0 {
        return Err(bad());
    }
    // 100 % of one CPU is 1 s (1e6 us) of CPU time per second
    Ok(Some(CpuPct((usec / 1e4).round() as u64)))
}

/// The `UNIT_RESULT` the user manager logged for a unit, from `journalctl -o json` lines.
fn cause_from_journal(lines: &str, limit: Option<&str>) -> StartFailure {
    let mut result = None;
    for line in lines.lines() {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(v) => result = v.get("UNIT_RESULT").and_then(|r| r.as_str()).map(String::from).or(result),
            Err(e) => return StartFailure::Unknown { why: format!("journalctl gave a line that is not JSON: {e}") },
        }
    }
    match result.as_deref() {
        Some("oom-kill") => StartFailure::OutOfMemory { limit: limit.map(String::from) },
        Some(r) => StartFailure::Ended { result: r.to_string() },
        None => StartFailure::Unknown { why: "the journal holds no result for its unit".to_string() },
    }
}

/// `systemctl is-active` result: exit 0 is active, 3 is inactive or failed, 4 is no such unit. Any other exit (1: cannot reach
/// the bus, say) says nothing about the unit and is an error, never "not active".
fn is_active_from(o: &proc::Out, unit: &str) -> Result<bool> {
    match o.code {
        Some(0) => Ok(true),
        Some(3 | 4) => Ok(false),
        c => Err(Error::Other(format!("systemctl is-active {unit}: exit {c:?}: {}", o.stderr.trim()))),
    }
}

/// `systemctl list-units` lines -> ids of the job units that exist (active, activating, deactivating, reloading).
pub fn parse_live_units(text: &str, prefix: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || !matches!(f[2], "active" | "activating" | "deactivating" | "reloading") {
            continue;
        }
        if let Some(id) = f[0].strip_prefix(prefix).and_then(|r| r.strip_suffix(".service")) {
            if crate::core::record::is_job_id(id) {
                ids.insert(id.to_string());
            }
        }
    }
    ids
}

impl Backend for Systemd {
    fn unit_prefix(&self) -> &str {
        &self.unit_prefix
    }

    fn start_failure_hint(&self, id: &str) -> String {
        format!("journalctl --user -u {}{id}", self.unit_prefix)
    }

    /// `--collect` removes the failed unit at once, so its result is read from the journal.
    fn start_failure(&self, rec: &JobRecord) -> StartFailure {
        let unit = self.unit(rec.id());
        let limit = self.memory_max_override.as_deref().or_else(|| rec.str("mem_limit").filter(|m| !m.is_empty()));
        let mut cause = StartFailure::Unknown { why: String::new() };
        // the manager's lines can reach the journal a moment after the unit has ended
        for _ in 0..20 {
            cause = match proc::run(userbus::command("journalctl").args(["--user", "-u", &unit, "-o", "json", "--no-pager"]), Some(Duration::from_secs(10))) {
                Ok(o) if o.succeeded() => cause_from_journal(&o.stdout, limit),
                Ok(o) => return StartFailure::Unknown { why: format!("journalctl failed: {}", o.stderr.trim()) },
                Err(e) => return StartFailure::Unknown { why: e.to_string() },
            };
            if !matches!(cause, StartFailure::Unknown { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        cause
    }

    fn launch(&self, rec: &JobRecord) -> std::result::Result<(), LaunchError> {
        guard_unit("start", &self.unit(rec.id()))?;
        let args = self.launch_args(rec)?;
        crate::core::exe::present(&self.exe).map_err(|e| LaunchError::Start(e.to_string()))?;
        let o = proc::run(userbus::command("systemd-run").args(&args), Some(Duration::from_secs(30)))?;
        if o.succeeded() {
            Ok(())
        } else {
            Err(LaunchError::Start(format!("systemd-run failed: {}", o.stderr.trim())))
        }
    }

    fn is_active(&self, id: &str) -> Result<bool> {
        let o = self.systemctl(&["is-active", "--quiet", &self.unit(id)], Some(Duration::from_secs(10)))?;
        is_active_from(&o, &self.unit(id))
    }

    fn live(&self) -> Result<HashSet<String>> {
        let o = self.systemctl(&["list-units", &format!("{}*", self.unit_prefix), "--all", "--plain", "--no-legend"], Some(Duration::from_secs(10)))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("systemctl list-units failed: {}", o.stderr.trim())));
        }
        Ok(parse_live_units(&o.stdout, &self.unit_prefix))
    }

    fn stop(&self, id: &str, grace: Duration) -> Result<()> {
        guard_unit("stop", &self.unit(id))?;
        let o = self.systemctl(&["stop", &self.unit(id)], Some(grace + Duration::from_secs(15)))?;
        // A unit that is already gone is a stop that happened; anything else is a failure.
        if o.succeeded() || o.stderr.contains("not loaded") {
            Ok(())
        } else {
            Err(Error::Other(format!("systemctl stop {}: {}", self.unit(id), o.stderr.trim())))
        }
    }

    fn unit_mem_max(&self, id: &str) -> Result<Option<u64>> {
        let unit = self.unit(id);
        let o = self.systemctl(&["show", &unit, "-p", "MemoryMax"], Some(Duration::from_secs(10)))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("systemctl show {unit}: {}", o.stderr.trim())));
        }
        if !o.stdout.lines().any(|l| l.starts_with("MemoryMax=")) {
            return Err(Error::Other(format!("systemctl show {unit} gave no MemoryMax")));
        }
        Ok(parse_slice_props(&o.stdout, &unit)?.1)
    }

    fn set_unit_mem_max(&self, id: &str, max: Option<u64>) -> Result<()> {
        let unit = self.unit(id);
        guard_unit("set-property", &unit)?;
        // no swap under a limit, as `launch_args` starts a job with one
        let (mem, swap) = match max {
            Some(n) => (format!("MemoryMax={n}"), "MemorySwapMax=0"),
            None => ("MemoryMax=infinity".to_string(), "MemorySwapMax=infinity"),
        };
        let o = self.systemctl(&["set-property", "--runtime", &unit, &mem, swap], Some(Duration::from_secs(15)))?;
        if o.succeeded() {
            Ok(())
        } else {
            Err(Error::Other(format!("systemctl set-property {unit} {mem}: {}", o.stderr.trim())))
        }
    }

    fn freeze(&self, id: &str) -> Result<()> {
        guard_unit("freeze", &self.unit(id))?;
        let o = self.systemctl(&["freeze", &self.unit(id)], Some(Duration::from_secs(15)));
        match o {
            Ok(o) if o.succeeded() => Ok(()),
            Ok(o) => Err(Error::Other(o.stderr.trim().to_string())),
            Err(e) => {
                // The kernel may finish freezing after systemctl gave up: undo it.
                let thaw = match self.thaw(id) {
                    Ok(()) => String::new(),
                    Err(t) => format!("; thawing it again also failed, so it may be left frozen: {t}"),
                };
                Err(Error::Other(format!("timed out (a process stuck in I/O?): {e}{thaw}")))
            }
        }
    }

    fn thaw(&self, id: &str) -> Result<()> {
        guard_unit("thaw", &self.unit(id))?;
        let o = self.systemctl(&["thaw", &self.unit(id)], Some(Duration::from_secs(15)))?;
        if o.succeeded() {
            Ok(())
        } else {
            Err(Error::Other(o.stderr.trim().to_string()))
        }
    }

    fn reclaim(&self, cg: &str, bytes: HeldBytes) -> Result<()> {
        let p = std::path::Path::new("/proc/swaps");
        let swaps = std::fs::read_to_string(p).map_err(|e| Error::io("read", p, e))?;
        cgroup::reclaim(std::path::Path::new(cgroup::ROOT), cg, bytes, &swaps)
    }

    fn stats(&self, rec: &JobRecord) -> Option<JobStats> {
        let cg = rec.str("cgroup")?;
        let s = cgroup::stats(cg)?;
        Some(JobStats {
            cpu_usec: s.cpu_usec,
            mem: s.mem,
            mem_peak: s.mem_peak,
            held: cgroup::held_or_gone(cg, cgroup::held(&cgroup::dir(cg))),
            pids: s.pids,
            runnable: cgroup::runnable(cg),
            io: cgroup::io(cg),
            cpu_some_usec: s.cpu_some_usec,
            cpu_full_usec: s.cpu_full_usec,
        })
    }

    fn jobs_cap(&self) -> Result<u64> {
        match self.jobs_slice_props()?.1 {
            Some(n) => Ok(n),
            None if self.unlimited_slice_by_design => self.config.mem_cap(),
            None => unlimited_slice_cap(&self.config, &self.jobs_slice),
        }
    }

    fn jobs_quota(&self) -> Result<Option<CpuPct>> {
        let o = self.systemctl(&["show", &self.jobs_slice, "-p", "CPUQuotaPerSecUSec"], Some(Duration::from_secs(10)))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("systemctl show {}: {}", self.jobs_slice, o.stderr.trim())));
        }
        parse_quota(&o.stdout, &self.jobs_slice)
    }

    fn jobs_held(&self) -> Result<u64> {
        slice_held(self.jobs_slice_props()?.0, &self.jobs_slice, false)
    }

    fn ensure_jobs_slice(&self) -> Result<()> {
        let o = self.systemctl(&["start", "--", &self.jobs_slice], Some(Duration::from_secs(30)))?;
        if o.code != Some(0) {
            return Err(Error::Other(format!("cannot start {}: {}", self.jobs_slice, o.stderr.trim())));
        }
        Ok(())
    }

    fn jobs_held_strict(&self) -> Result<u64> {
        slice_held(self.jobs_slice_props()?.0, &self.jobs_slice, true)
    }

    fn cgroup_held(&self, cg: &str) -> Result<u64> {
        cgroup::held(&cgroup::dir(cg))
    }

    fn oom_snapshot(&self, cgroup_rel: &str) -> OomSnapshot {
        OomSnapshot(cgroup::oom_events(cgroup_rel))
    }

    fn oom_note(&self, rec: &JobRecord, cg: &str, before: &OomSnapshot) -> Option<String> {
        let kills = cgroup::oom_kill(cg);
        if kills == 0 {
            return None;
        }
        // These readings only word the note; the kill itself is certain, so a failed reading degrades the words, not the fact.
        let slice = match self.jobs_slice_props() {
            // fallback: no jobs slice folder: the kill note names no folder; the kill itself is certain
            Ok(p) => p.0.unwrap_or_default(),
            Err(e) => {
                crate::core::fallback::used("memory-kill note", e, "no jobs slice folder");
                PathBuf::new()
            }
        };
        let cap = self.jobs_cap();
        // fallback: logged each time by fallback::used
        let cap_text = cap.as_ref().map(|c| oom::gb(*c)).unwrap_or_else(|e| {
            crate::core::fallback::used("memory-kill note", e, "`?` for the jobs cap");
            "?".into()
        });
        let limit = oom::oom_limit(cg, &before.0, rec, &slice, &cap_text);
        let capped = oom::oom_cap_hit(cg, &before.0, &slice);
        let live_peak = cgroup::stats(cg).and_then(|s| s.mem_peak);
        // unclamped: the advice itself says when the need is above the cap
        let need = super::memcheck::held_or_peak(super::memcheck::held_peak(rec), live_peak, None);
        if need.is_some_and(|n| n.source == super::memcheck::NeedSource::CgroupPeak) {
            // with no held peak, the cgroup's sizes the note's advice
            super::memcheck::say_cgroup_peak(1, super::memcheck::FallbackUse::KillNote);
        }
        let others = if capped { self.others(rec.id()) } else { vec![] };
        let facts = oom::KillFacts {
            peak: live_peak.map(oom::PeakBytes),
            held: need.filter(|n| n.source == super::memcheck::NeedSource::HeldPeak).map(|n| super::memcheck::HeldBytes(n.bytes)),
            limit: oom::own_limit(rec.str("mem_limit")),
            ceiling: oom::admissible(cap),
            cap_hit: capped,
        };
        Some(oom::kill_note(kills, &limit, &oom::oom_hint(&facts, &others)))
    }

    fn own_cgroup(&self) -> Result<String> {
        cgroup::own()
    }

    /// Every process in the runner's own cgroup but the runner: a process stays in it whatever group or session it makes.
    fn cleanup(&self, cg: &str) -> Result<Vec<Survivor>> {
        let mine = cgroup::own()?;
        if mine != cg {
            return Err(Error::Other(format!("cleanup of {cg} refused: this process is in {mine}, and only a runner ends its own job's processes")));
        }
        survivors::kill_all(&|| cgroup::members(&cgroup::dir(cg), std::process::id() as i32), &|| Ok(()))
    }
}

impl Systemd {
    /// `(name, bytes held)` of the other live jobs with a readable cgroup, largest first.
    fn others(&self, skip: &str) -> Vec<(String, u64)> {
        let scan = match super::jobscan::runner_jobs(&self.state, None) {
            Ok(s) => s,
            Err(e) => {
                // the hint is only advice added to a kill note: leave the list out and say why
                crate::core::fallback::used_once("others", "other jobs in a memory-kill note", e, "no list");
                return vec![];
            }
        };
        let mut out: Vec<(String, u64)> = scan
            .jobs
            .iter()
            .filter(|j| j.id() != skip && matches!(j.state(), "running" | "paused"))
            .filter_map(|j| {
                let cg = j.str("cgroup")?;
                let held = cgroup::held_or_gone(cg, self.cgroup_held(cg)).filter(|h| *h > 0)?;
                // fallback: a job with no name is shown by its ID
                Some((j.str("name").unwrap_or(j.id()).to_string(), held))
            })
            .collect();
        out.sort_by_key(|x| std::cmp::Reverse(x.1));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;

    #[test]
    fn the_journal_result_names_the_cause_of_a_failed_start() {
        // lines as systemd 255 wrote them for a unit killed at MemoryMax=4M (other fields left out)
        let oom = concat!(
            r#"{"MESSAGE":"Started x.service.","JOB_RESULT":"done"}"#, "\n",
            r#"{"MESSAGE":"x.service: A process of this unit has been killed by the OOM killer."}"#, "\n",
            r#"{"MESSAGE":"x.service: Failed with result 'oom-kill'.","UNIT_RESULT":"oom-kill"}"#, "\n"
        );
        assert_eq!(cause_from_journal(oom, Some("64M")), StartFailure::OutOfMemory { limit: Some("64M".into()) });
        assert_eq!(cause_from_journal(r#"{"UNIT_RESULT":"exit-code"}"#, None), StartFailure::Ended { result: "exit-code".into() });
        assert!(matches!(cause_from_journal(r#"{"MESSAGE":"Started x.service."}"#, None), StartFailure::Unknown { .. }));
        assert!(matches!(cause_from_journal("-- No entries --", None), StartFailure::Unknown { .. }));
    }

    #[test]
    fn a_slice_with_no_cgroup_holds_nothing_for_the_start_check_and_is_an_error_for_the_guard() {
        assert_eq!(slice_held(None, "jobs.slice", false).unwrap(), 0);
        assert!(slice_held(None, "jobs.slice", true).unwrap_err().to_string().contains("jobs.slice has no cgroup"));
    }

    fn sd() -> Systemd {
        let cfg = Config::parse(None, "x", &|n| match n {
            "HOME" => Some("/hm/u".into()),
            "JOBS_STATE" => Some("/state/dir".into()),
            _ => None,
        })
        .unwrap();
        Systemd::new(cfg, "/cfg/job.toml".into(), "/bin/job".into(), "job-", "jobs.slice")
    }

    fn rec(extra: &str) -> JobRecord {
        JobRecord::parse(&format!(
            r#"{{"id":"1217-110000-ab05","state":"starting","name":"sleep","project":"proj","slice":"jobs-proj.slice","cwd":"/w","nice":10{extra}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn launch_args_follow_python() {
        // Expected from job.py launch() (13362-13392): the same flags in the same order; design section 5 adds the two
        // --setenv (JOB_CONFIG, resolved state folder) and the binary in place of python3 + job.py.
        let a = sd().launch_args(&rec("")).unwrap();
        let expect = [
            "--user",
            "--quiet",
            "--collect",
            "--unit=job-1217-110000-ab05",
            "--slice=jobs-proj.slice",
            "--description=job 1217-110000-ab05 [proj] sleep",
            "-p",
            "Nice=10",
            "-p",
            "CPUWeight=100",
            "-p",
            "TimeoutStopSec=30",
            "-p",
            "KillMode=mixed",
            "-p",
            "OOMPolicy=stop",
            "--working-directory=/w",
            "--setenv=JOB_CONFIG=/cfg/job.toml",
            "--setenv=JOBS_STATE=/state/dir",
            "/bin/job",
            "_exec",
            "1217-110000-ab05",
        ];
        assert_eq!(a, expect);
    }

    #[test]
    fn config_variables_are_passed_after_the_state_folder() {
        let a = sd().with_config_env(vec![("JOBS_MEM_CAP".into(), "300M".into()), ("JOBS_STATE".into(), "/ignored".into())]).launch_args(&rec("")).unwrap();
        let i = a.iter().position(|x| x == "--setenv=JOBS_STATE=/state/dir").unwrap();
        assert_eq!(a[i + 1], "--setenv=JOBS_MEM_CAP=300M");
        assert_eq!(a[i + 2], "/bin/job");
    }

    #[test]
    fn mem_limit_adds_a_hard_cap_before_the_command() {
        let a = sd().launch_args(&rec(r#","mem_limit":"256M""#)).unwrap();
        let i = a.iter().position(|x| x == "MemoryMax=256M").unwrap();
        assert_eq!(a[i - 1], "-p");
        assert_eq!(a[i + 1..i + 3], ["-p", "MemorySwapMax=0"]);
        assert_eq!(a[i + 3], "/bin/job");
        let none = sd().launch_args(&rec(r#","mem_limit":null"#)).unwrap();
        assert!(!none.iter().any(|x| x.starts_with("MemoryMax")));
    }

    #[test]
    fn hidden_folders_are_one_property_each_and_none_when_scoring() {
        // Expected from systemd.exec(5): InaccessiblePaths= takes a space-separated list with quoting, so each path is quoted.
        let folders = r#","sealed_hidden":["/w/one","/w/a b/two"]"#;
        let a = sd().launch_args(&rec(folders)).unwrap();
        let got: Vec<&String> = a.iter().filter(|x| x.starts_with("InaccessiblePaths=")).collect();
        assert_eq!(got, [r#"InaccessiblePaths="/w/one""#, r#"InaccessiblePaths="/w/a b/two""#]);
        for p in got {
            assert_eq!(a[a.iter().position(|x| x == p).unwrap() - 1], "-p");
        }
        let scoring = sd().launch_args(&rec(&format!(r#"{folders},"score":true"#))).unwrap();
        assert!(!scoring.iter().any(|x| x.starts_with("InaccessiblePaths=")), "{scoring:?}");
        assert!(sd().launch_args(&rec(r#","sealed_hidden":"/w/one""#)).is_err(), "a malformed list must not start a job unhidden");
    }

    #[test]
    fn test_prefix_changes_the_unit_name() {
        let mut s = sd();
        s.unit_prefix = "jobrs-test-".into();
        let a = s.launch_args(&rec("")).unwrap();
        assert!(a.contains(&"--unit=jobrs-test-1217-110000-ab05".to_string()));
        assert_eq!(s.unit("x"), "jobrs-test-x.service");
    }

    #[test]
    fn missing_record_keys_are_errors() {
        let r = JobRecord::parse(r#"{"id":"1217-110000-ab05","state":"starting"}"#).unwrap();
        assert!(sd().launch_args(&r).unwrap_err().to_string().contains("slice"));
    }

    #[test]
    fn jobs_slice_from_project_slice() {
        assert_eq!(jobs_slice_of("jobs-alpha_main.slice").unwrap(), "jobs.slice");
        assert_eq!(jobs_slice_of("jobrs-test.slice").unwrap(), "jobrs.slice");
        assert!(jobs_slice_of("jobs.slice").is_err());
        assert!(jobs_slice_of("x").is_err());
    }

    #[test]
    fn list_units_parse() {
        let t = "  job-1217-101344-08fc.service  loaded active   running job 1217-101344-08fc [p] x\n\
                 job-1217-101345-832c.service  loaded inactive dead    job\n\
                 job-1217-101346-8958.service  loaded deactivating stop-sigterm job\n\
                 jobs-analytics.service  loaded active running x\n\
                 job-notanid.service loaded active running y\n";
        let ids = parse_live_units(t, "job-");
        let mut v: Vec<_> = ids.into_iter().collect();
        v.sort();
        assert_eq!(v, ["1217-101344-08fc", "1217-101346-8958"]);
    }

    /// The spellings are systemd.time(7)'s; 100 % of one CPU is 1 s of CPU time per second.
    #[test]
    fn slice_quota_spellings() {
        let q = |v: &str| parse_quota(&format!("CPUQuotaPerSecUSec={v}\n"), "jobs.slice");
        assert_eq!(q("infinity").unwrap(), None);
        for (v, pct) in [("20s", 2000), ("1min 36s", 9600), ("1.5s", 150), ("500ms", 50)] {
            assert_eq!(q(v).unwrap(), Some(CpuPct(pct)), "{v}");
        }
        for bad in ["", "20", "2d", "x"] {
            assert!(q(bad).unwrap_err().to_string().contains("jobs.slice"), "{bad:?}");
        }
    }

    #[test]
    fn slice_props() {
        let (cg, max) = parse_slice_props("ControlGroup=/user.slice/jobs.slice\nMemoryMax=12884901888\n", "jobs.slice").unwrap();
        assert_eq!((cg.unwrap(), max), (PathBuf::from("/sys/fs/cgroup/user.slice/jobs.slice"), Some(12884901888)));
        let (cg, max) = parse_slice_props("ControlGroup=\nMemoryMax=infinity\n", "jobs.slice").unwrap();
        assert_eq!((cg, max), (None, None));
        assert!(parse_slice_props("MemoryMax=lots\n", "jobs.slice").is_err());
    }

    #[test]
    fn is_active_says_not_active_only_for_exit_3_and_4() {
        let out = |code| proc::Out { pid: 0, code, stdout: String::new(), stderr: "Failed to connect to bus".into() };
        assert!(is_active_from(&out(Some(0)), "u").unwrap());
        assert!(!is_active_from(&out(Some(3)), "u").unwrap() && !is_active_from(&out(Some(4)), "u").unwrap());
        for bad in [Some(1), Some(2), None] {
            assert!(is_active_from(&out(bad), "u").unwrap_err().to_string().contains("Failed to connect to bus"), "{bad:?}");
        }
    }

    #[test]
    fn an_unlimited_slice_uses_the_cap_and_says_so() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            Config::parse(None, "x", &move |n| vars.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string())).unwrap()
        };
        let before = crate::core::fallback::count();
        assert_eq!(unlimited_slice_cap(&cfg(&[("HOME", "/h"), ("JOBS_MEM_CAP", "3G")]), "jobs.slice").unwrap(), 3 << 30);
        let ram = unlimited_slice_cap(&cfg(&[("HOME", "/h")]), "jobs.slice").unwrap();
        assert_eq!(ram, crate::core::config::mem_total_bytes().unwrap() / 4 * 3);
        assert!(crate::core::fallback::count() >= before + 2, "each use is counted");
    }

    #[test]
    fn this_machine_supports_the_backend() {
        if userbus::command("systemctl").args(["--user", "show-environment"]).output().is_ok_and(|o| o.status.success()) {
            Systemd::check_support().unwrap();
        } else {
            eprintln!("skipped this_machine_supports_the_backend: needs a systemd user manager (systemctl --user), and none answers here");
        }
    }

    // Linux only: reads a stand-in cgroup through /sys/fs/cgroup, which macOS does not have
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kill_note_says_its_fallback_after_admission_said_one() {
        use crate::core::fallback::own;
        // a stand-in cgroup with one oom_kill and a 5 GB peak; `dir` joins it to /sys/fs/cgroup, so the path climbs out
        let tmp = std::env::temp_dir().join(format!("jobrs-oomnote-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        for (file, text) in [("memory.events", "oom_kill 1\n"), ("cpu.stat", "usage_usec 1\n"), ("memory.peak", "5368709120\n")] {
            std::fs::write(tmp.join(file), text).unwrap();
        }
        let cg = format!("/../../..{}", tmp.display());
        let past = JobRecord::parse(r#"{"id":"o","state":"failed","cmd":"c","cwd":"/w","mem_peak":6442450944,"ended":5.0}"#).unwrap();
        let bare = JobRecord::parse(r#"{"id":"n","state":"starting","cmd":"c","cwd":"/w"}"#).unwrap();
        crate::run::memcheck::need(&bare, &[past], crate::run::memcheck::SizeRule::Today, None);
        let said = own::said().len();
        let note = sd().oom_note(&rec(""), &cg, &OomSnapshot::default()).expect("a kill");
        assert!(note.contains("; peak 5.0 GB; rerun with --mem 7.5G"), "{note}");
        let lines = own::said().split_off(said);
        assert_eq!(lines.iter().filter(|l| l.contains("(memory need of a run): 1 record has no held_peak")).count(), 1, "{lines:?}");
        // with a held peak the note is sized by it and says no fallback
        let said = own::said().len();
        let note = sd().oom_note(&rec(r#","held_peak":4294967296"#), &cg, &OomSnapshot::default()).expect("a kill");
        assert!(note.contains("(4.0 GB held without page cache)"), "{note}");
        assert!(!own::said().split_off(said).iter().any(|l| l.contains("memory need of a run")));
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
