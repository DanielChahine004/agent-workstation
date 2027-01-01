//! The `Posix` back-end (design section 5): jobs on a machine without systemd (a Linux container, macOS). The runner
//! (`job _exec ID`) is the root of the job's process tree and leads its own session; the command runs in its own process group
//! below it. On Linux the runner is a child subreaper, so processes the command orphans stay in its tree. The job is the
//! runner and every process below it by parent pid.
//!
//! * start: `nice -n N <exe> _exec ID` in the background of a short `sh`, which prints the runner's pid; the runner's pid and
//!   start time go to `<state>/posix/<unit>.pid`. The job record's `cgroup` is `posix:<runner pid>`.
//! * liveness: the pid file names a process that has the same start time and is not a zombie.
//! * stop: SIGTERM to the runner (it signals the command's group and escalates), then SIGKILL to the whole tree after the grace.
//! * pause, resume: SIGSTOP, SIGCONT to every process of the tree except the runner.
//! * memory cap of a job: the runner sums the tree's held memory about once a second ([`Backend::watch`]); over `--mem` it stops
//!   the job and records "out of memory". A job that grows and ends between two readings is not caught.
//! * readings: `/proc` on Linux, one `ps` per poll on macOS (see [`super::ptable`]).

use super::backend::{Backend, JobStats, LaunchError, OomSnapshot};
use super::ptable::{self, Proc};
use super::survivors::{self, Survivor};
use super::{oom, proc};
use crate::core::config::Config;
use crate::core::record::{is_job_id, JobRecord};
use crate::core::state::{create_dir_all, guard_unit, remove_file, write_atomic, Mode, State};
use crate::core::{fallback, units, Error, Result};
use rustix::process::{kill_process, Pid, Signal};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Prefix of a record's `cgroup` for a job this back-end runs: `posix:<runner pid>`.
pub const CG_PREFIX: &str = "posix:";
/// Environment variable that tells a runner it runs under this back-end.
pub const RUNNER_ENV: &str = "JOB_BACKEND";
/// Test runs: the runner reads this as the memory cap of every job (set by `launch` from `with_memory_max`).
pub const MEMORY_MAX_ENV: &str = "JOB_POSIX_MEMORY_MAX";

pub struct Posix {
    config: Config,
    state: State,
    config_path: PathBuf,
    exe: PathBuf,
    unit_prefix: String,
    config_env: Vec<(String, String)>,
    memory_max_override: Option<String>,
    /// Highest held memory this process has seen per `cgroup` text.
    peaks: Mutex<HashMap<String, u64>>,
    /// The memory-kill note per `cgroup` text, set by [`Backend::watch`].
    kills: Mutex<HashMap<String, String>>,
}

/// A runner found through its pid file. A process is named by its pid and start time (the start time tells a process from a
/// later one that reuses the pid). `command` is the job's command once the runner started it: it leads a session of its own
/// (`setsid`), so its pid is the session id, and the session is written down so the job's processes can be found when the
/// runner has gone.
struct Runner {
    pid: i32,
    start: String,
    command: Option<(i32, String)>,
}

fn pid_of(cg: &str) -> Result<i32> {
    cg.strip_prefix(CG_PREFIX).ok_or_else(|| Error::Record(format!("cgroup {cg:?} is not a Posix back-end job (`posix:<pid>`)")))?.parse().map_err(|_| Error::Record(format!("cgroup {cg:?} has no pid")))
}

fn pid_arg(pid: i32) -> Result<Pid> {
    Pid::from_raw(pid).ok_or_else(|| Error::Other(format!("bad pid {pid}")))
}

/// Send `sig` to `pid`. A process that is already gone is not an error: the signal's aim is reached.
fn signal(pid: i32, sig: Signal) -> Result<()> {
    match kill_process(pid_arg(pid)?, sig) {
        Ok(()) => Ok(()),
        // fallback: a process that has already ended needs no signal, the aim of every signal here
        Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(e) => Err(Error::Other(format!("cannot send {sig:?} to process {pid}: {e}"))),
    }
}

/// The running jobs `(id, runner)`, then the ids whose pid file could not be read.
type Runners = (Vec<(String, Runner)>, Vec<String>);

impl Posix {
    pub fn new(config: Config, config_path: PathBuf, exe: PathBuf, unit_prefix: &str) -> Self {
        let state = config.state();
        Posix { config, state, config_path, exe, unit_prefix: unit_prefix.to_string(), config_env: vec![], memory_max_override: None, peaks: Default::default(), kills: Default::default() }
    }

    /// Pass these config variables (`name`, `value`) to every runner.
    pub fn with_config_env(mut self, vars: Vec<(String, String)>) -> Self {
        self.config_env = vars;
        self
    }

    /// Cap every job at this size whatever the record says (test runs on a live machine).
    pub fn with_memory_max(mut self, max: &str) -> Self {
        self.memory_max_override = Some(max.to_string());
        self
    }

    /// Prefix of a record's `unit_prefix` for a job this back-end runs in production: not Systemd's `job-`, so the two never share a name.
    pub const PREFIX: &'static str = "jobp-";

    pub fn unit(&self, id: &str) -> String {
        format!("{}{id}", self.unit_prefix)
    }

    fn pid_dir(&self) -> PathBuf {
        self.state.dir().join("posix")
    }

    fn pid_file(&self, id: &str) -> PathBuf {
        self.pid_dir().join(format!("{}.pid", self.unit(id)))
    }

    fn command_file(&self, id: &str) -> PathBuf {
        self.pid_dir().join(format!("{}.cmd", self.unit(id)))
    }

    fn read_runner(&self, id: &str) -> Result<Option<Runner>> {
        let f = self.pid_file(id);
        let text = match std::fs::read_to_string(&f) {
            Ok(t) => t,
            // fallback: no pid file means this back-end never started the job
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read", &f, e)),
        };
        let bad = |f: &Path, t: &str| Error::Other(format!("{}: expected `<pid> <start time>`, found {t:?}", f.display()));
        let pair = |f: &Path, t: &str| -> Result<(i32, String)> {
            let (pid, start) = t.trim().split_once(' ').ok_or_else(|| bad(f, t))?;
            Ok((pid.parse().map_err(|_| bad(f, t))?, start.to_string()))
        };
        let (pid, start) = pair(&f, &text)?;
        // written by the runner itself once the command has started, in a file of its own (the launcher writes the first)
        let cf = self.command_file(id);
        let command = match std::fs::read_to_string(&cf) {
            Ok(t) => Some(pair(&cf, &t)?),
            // fallback: no command file means the command has not started yet
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io("read", &cf, e)),
        };
        Ok(Some(Runner { pid, start, command }))
    }

    /// The runner's table entry when the runner still runs (same pid, same start time, not a zombie).
    fn alive<'a>(r: &Runner, all: &'a [Proc]) -> Option<&'a Proc> {
        all.iter().find(|p| p.pid == r.pid && p.start == r.start && !ptable::is_zombie(p))
    }

    /// `(job id, pid file name, cause)` of each pid file that cannot be read or parsed. Reads only.
    fn damaged_files(&self) -> Result<Vec<(String, String, String)>> {
        let dir = self.pid_dir();
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            // fallback: no pid folder means no job was ever started here
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::io("read", &dir, e)),
        };
        let mut out = vec![];
        for e in rd {
            let name = e.map_err(|e| Error::io("read", &dir, e))?.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix(&self.unit_prefix).and_then(|r| r.strip_suffix(".pid")).filter(|id| is_job_id(id)) else { continue };
            if let Err(e) = self.read_runner(id) {
                out.push((id.to_string(), name.clone(), e.to_string()));
            }
        }
        out.sort();
        Ok(out)
    }

    /// `(runner pid, ids)` of every job this back-end has running now. Pid files of ended runners are removed. A pid file that cannot
    /// be read is skipped (the other jobs are still checked); its job id is returned in the second list, and the status names the
    /// file ([`Backend::damaged`]).
    fn runners(&self, all: &[Proc]) -> Result<Runners> {
        let dir = self.pid_dir();
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            // fallback: no pid folder means no job was ever started here
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], vec![])),
            Err(e) => return Err(Error::io("read", &dir, e)),
        };
        let (mut out, mut unreadable) = (vec![], vec![]);
        for e in rd {
            let e = e.map_err(|e| Error::io("read", &dir, e))?;
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix(&self.unit_prefix).and_then(|r| r.strip_suffix(".pid")) else { continue };
            if !is_job_id(id) {
                continue;
            }
            let read = match self.read_runner(id) {
                Ok(r) => r,
                Err(e) => {
                    crate::core::fallback::used_once(id, "posix pid file", &e, "that job unchecked this round and listed in the status's bad_files");
                    unreadable.push(id.to_string());
                    continue;
                }
            };
            match read {
                Some(r) if Self::alive(&r, all).is_some() => out.push((id.to_string(), r)),
                Some(r) => {
                    // the runner has ended; whatever it left in its session has no owner, so it ends with the job
                    Self::kill_session(&r, all)?;
                    remove_file(&self.command_file(id))?;
                    remove_file(&e.path())?;
                }
                None => {}
            }
        }
        Ok((out, unreadable))
    }

    /// Every process that still runs in the command's session (the runner, which leads its own, is not included). Empty when the
    /// session id is unusable: the table has no session ids (macOS), the id is this process's own session or init's, or its leader's
    /// pid now belongs to another process (the pid was reused, so the id may name a new session).
    fn session_members(r: &Runner, all: &[Proc]) -> Vec<i32> {
        // fallback: a command that has not started has no session to end
        let Some((sid, start)) = &r.command else { return vec![] };
        let own = all.iter().find(|p| p.pid == std::process::id() as i32).and_then(|p| p.sid);
        if *sid <= 1 || Some(*sid) == own {
            return vec![];
        }
        if all.iter().any(|p| p.pid == *sid && &p.start != start && !ptable::is_zombie(p)) {
            return vec![];
        }
        all.iter().filter(|p| p.sid == Some(*sid) && !ptable::is_zombie(p)).map(|p| p.pid).collect()
    }

    /// SIGKILL every process left in the runner's session; returns how many were signalled.
    fn kill_session(r: &Runner, all: &[Proc]) -> Result<usize> {
        let members = Self::session_members(r, all);
        for pid in &members {
            survivors::send(*pid, Signal::KILL)?;
        }
        Ok(members.len())
    }

    /// End the processes left in the session of a runner that is gone: SIGTERM, SIGKILL after `grace`.
    fn end_session(r: &Runner, grace: Duration) -> Result<()> {
        let members = Self::session_members(r, &ptable::snapshot()?);
        if members.is_empty() {
            return Ok(());
        }
        for pid in &members {
            survivors::send(*pid, Signal::TERM)?;
        }
        let until = Instant::now() + grace;
        while Instant::now() < until {
            if Self::session_members(r, &ptable::snapshot()?).is_empty() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Self::kill_session(r, &ptable::snapshot()?)?;
        for _ in 0..100 {
            if Self::session_members(r, &ptable::snapshot()?).is_empty() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(Error::Other(format!("processes of the command session {:?} are still alive after SIGKILL", r.command)))
    }

    fn tree(all: &[Proc], root: i32) -> Vec<&Proc> {
        let ids: HashSet<i32> = ptable::descendants(all, root).into_iter().chain(std::iter::once(root)).collect();
        all.iter().filter(|p| ids.contains(&p.pid) && !ptable::is_zombie(p)).collect()
    }

    /// Memory one process holds; a process that ended between the table and this reading holds nothing.
    fn held_now(p: &Proc) -> Result<u64> {
        match ptable::held(p) {
            Ok(h) => Ok(h),
            // fallback: a process that has ended since the table was read holds no memory now (the kernel says "no such file" once
            // it is reaped and "no such process" before)
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound || source.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => Ok(0),
            // fallback: another user's process (a root child) shows only its resident size: count that, logged once per process
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::PermissionDenied => {
                fallback::used_once(&p.pid.to_string(), "memory of a process", format!("pid {}: {source}", p.pid), "its resident size");
                Ok(p.rss)
            }
            Err(e) => Err(e),
        }
    }

    fn tree_held(all: &[Proc], root: i32) -> Result<u64> {
        let mut n = 0;
        for p in Self::tree(all, root) {
            n += Self::held_now(p)?;
        }
        Ok(n)
    }

    fn limit_of(&self, rec: &JobRecord) -> Result<Option<(u64, String)>> {
        let text = match (&self.memory_max_override, rec.str("mem_limit").filter(|m| !m.is_empty())) {
            (Some(o), _) => o.clone(),
            (None, Some(m)) => m.to_string(),
            (None, None) => return Ok(None),
        };
        Ok(Some((units::parse_size(&text)?, text)))
    }

    fn note_peak(&self, cg: &str, held: u64) -> u64 {
        let mut p = self.peaks.lock().expect("peak lock");
        let e = p.entry(cg.to_string()).or_insert(0);
        *e = (*e).max(held);
        *e
    }
}

impl Backend for Posix {
    fn unit_prefix(&self) -> &str {
        &self.unit_prefix
    }

    fn kind(&self) -> &str {
        "posix"
    }

    fn note_command(&self, id: &str, pid: u32) -> Result<()> {
        let all = ptable::snapshot()?;
        let p = all.iter().find(|p| p.pid == pid as i32).ok_or_else(|| Error::Other(format!("{id}: the command (pid {pid}) is not in the process table")))?;
        write_atomic(&self.command_file(id), format!("{} {}\n", p.pid, p.start).as_bytes(), Mode::Default)?;
        Ok(())
    }

    fn launch(&self, rec: &JobRecord) -> std::result::Result<(), LaunchError> {
        let id = rec.id();
        guard_unit("start", &self.unit(id))?;
        let need = |k: &str| rec.str(k).ok_or_else(|| Error::Record(format!("{id}: record has no `{k}`")));
        let cwd = need("cwd")?;
        if !Path::new(cwd).is_dir() {
            return Err(LaunchError::Start(format!("the working directory {cwd} does not exist")));
        }
        let nice = match rec.get("nice") {
            None => 10,
            Some(v) => v.as_i64().ok_or_else(|| Error::Record(format!("{id}: `nice` is not an integer")))?,
        };
        if !(-20..=19).contains(&nice) {
            return Err(LaunchError::Start(format!("nice {nice} is out of range (-20 to 19)")));
        }
        crate::core::exe::present(&self.exe).map_err(|e| LaunchError::Start(e.to_string()))?;
        create_dir_all(&self.pid_dir())?;
        let err_file = self.pid_dir().join(format!("{}.err", self.unit(id)));
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"nice -n "$3" "$0" _exec "$1" </dev/null >/dev/null 2>>"$2" & echo $!"#,
            &self.exe.display().to_string(),
            id,
            &err_file.display().to_string(),
            &nice.to_string(),
        ])
        .current_dir(cwd)
        .env(RUNNER_ENV, "posix")
        .env("JOB_CONFIG", &self.config_path)
        .env("JOBS_STATE", self.state.dir());
        for (k, v) in &self.config_env {
            if k != "JOB_CONFIG" && k != "JOBS_STATE" {
                cmd.env(k, v);
            }
        }
        if let Some(m) = &self.memory_max_override {
            cmd.env(MEMORY_MAX_ENV, m);
        }
        let o = proc::run(&mut cmd, Some(Duration::from_secs(30)))?;
        if !o.succeeded() {
            return Err(LaunchError::Start(format!("cannot start the runner: {}", o.stderr.trim())));
        }
        let pid: i32 = o.stdout.trim().parse().map_err(|_| LaunchError::Start(format!("the start shell gave {:?} where the runner's pid was expected", o.stdout.trim())))?;
        let all = ptable::snapshot()?;
        let Some(p) = all.iter().find(|p| p.pid == pid && !ptable::is_zombie(p)) else {
            // A runner that has already done its whole work is no failure: a job whose dependency failed is recorded `skipped` by its
            // runner within milliseconds. Only a runner that is gone while the record is still live is an error.
            let now = self.state.read_job(id)?;
            if !now.is_live() {
                return Ok(());
            }
            return Err(LaunchError::Start(format!("the runner (pid {pid}) ended at once; see {}", err_file.display())));
        };
        write_atomic(&self.pid_file(id), format!("{pid} {}\n", p.start).as_bytes(), Mode::Default)?;
        Ok(())
    }

    fn start_failure_hint(&self, id: &str) -> String {
        format!("{}", self.pid_dir().join(format!("{}.err", self.unit(id))).display())
    }

    fn is_active(&self, id: &str) -> Result<bool> {
        match self.read_runner(id)? {
            Some(r) => Ok(Self::alive(&r, &ptable::snapshot()?).is_some()),
            None => Ok(false),
        }
    }

    fn live(&self) -> Result<HashSet<String>> {
        let all = ptable::snapshot()?;
        let (run, unreadable) = self.runners(&all)?;
        // a job whose pid file cannot be read may still run: it is not marked lost
        Ok(run.into_iter().map(|(id, _)| id).chain(unreadable).collect())
    }

    fn damaged(&self) -> Result<Vec<(String, String)>> {
        Ok(self.damaged_files()?.into_iter().map(|(_, name, cause)| (self.pid_dir().join(name).display().to_string(), cause)).collect())
    }

    fn stop(&self, id: &str, grace: Duration) -> Result<()> {
        guard_unit("stop", &self.unit(id))?;
        let Some(r) = self.read_runner(id)? else { return Ok(()) };
        let alive = || -> Result<bool> { Ok(Self::alive(&r, &ptable::snapshot()?).is_some()) };
        if !alive()? {
            // the runner is gone (killed, crashed): its job's processes may still run, and stop ends them
            return Self::end_session(&r, grace);
        }
        signal(r.pid, Signal::TERM)?;
        let until = Instant::now() + grace + Duration::from_secs(15);
        while Instant::now() < until {
            if !alive()? {
                return Self::end_session(&r, grace);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // the runner did not end within its own escalation: kill everything of the job
        let all = ptable::snapshot()?;
        for pid in ptable::descendants(&all, r.pid) {
            signal(pid, Signal::KILL)?;
        }
        Self::kill_session(&r, &all)?;
        signal(r.pid, Signal::KILL)?;
        for _ in 0..100 {
            if !alive()? {
                return Self::end_session(&r, grace);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(Error::Other(format!("{id}: runner {} did not end after SIGKILL", r.pid)))
    }

    fn freeze(&self, id: &str) -> Result<()> {
        guard_unit("freeze", &self.unit(id))?;
        self.signal_tree(id, Signal::STOP)
    }

    fn thaw(&self, id: &str) -> Result<()> {
        guard_unit("thaw", &self.unit(id))?;
        self.signal_tree(id, Signal::CONT)
    }

    fn stats(&self, rec: &JobRecord) -> Option<JobStats> {
        let cg = rec.str("cgroup")?;
        let pid = match pid_of(cg) {
            Ok(p) => p,
            Err(e) => {
                fallback::used_once(cg, "readings of a job", e, "no readings");
                return None;
            }
        };
        let all = match ptable::snapshot() {
            Ok(a) => a,
            Err(e) => {
                fallback::used_once("snapshot", "readings of a job", e, "no readings");
                return None;
            }
        };
        let tree = Self::tree(&all, pid);
        if !tree.iter().any(|p| p.pid == pid) {
            return None;
        }
        let read = || -> Result<JobStats> {
            let (mut held, mut run, mut io): (u64, u64, Option<(u64, u64)>) = (0, 0, None);
            for p in &tree {
                held += Self::held_now(p)?;
                run += ptable::runnable(p)?;
                if let Some((pr, pw)) = ptable::io(p)? {
                    io = Some(match io {
                        Some((r, w)) => (r + pr, w + pw),
                        None => (pr, pw),
                    });
                }
            }
            let mem: u64 = tree.iter().map(|p| p.rss).sum();
            let peak = self.note_peak(cg, held).max(mem);
            Ok(JobStats { cpu_usec: tree.iter().map(|p| p.cpu_usec).sum(), mem: Some(mem), mem_peak: Some(peak), held: Some(held), pids: Some(tree.len() as u64), runnable: Some(run), io, cpu_some_usec: None, cpu_full_usec: None })
        };
        match read() {
            Ok(s) => Some(s),
            Err(e) => {
                fallback::used_once(cg, "readings of a job", e, "no readings");
                None
            }
        }
    }

    fn jobs_cap(&self) -> Result<u64> {
        self.config.mem_cap()
    }

    fn jobs_held(&self) -> Result<u64> {
        let all = ptable::snapshot()?;
        let mut counted: HashMap<i32, &Proc> = HashMap::new();
        for (_, r) in self.runners(&all)?.0 {
            counted.extend(Self::tree(&all, r.pid).into_iter().map(|p| (p.pid, p)));
        }
        // what outlived SIGKILL after its runner ended is in no tree: the record names it
        let left = survivors::alive(&super::jobscan::runner_jobs(&self.state, None)?.jobs)?;
        counted.extend(left.iter().map(|(_, _, p)| (p.pid, p)));
        let mut n = 0;
        for p in counted.values() {
            n += Self::held_now(p)?;
        }
        Ok(n)
    }

    fn cgroup_held(&self, cg: &str) -> Result<u64> {
        let pid = pid_of(cg)?;
        let all = ptable::snapshot()?;
        if !all.iter().any(|p| p.pid == pid && !ptable::is_zombie(p)) {
            return Err(Error::io("read", Path::new(&format!("/proc/{pid}")), std::io::Error::from(std::io::ErrorKind::NotFound)));
        }
        Self::tree_held(&all, pid)
    }

    fn oom_snapshot(&self, _: &str) -> OomSnapshot {
        OomSnapshot::default()
    }

    fn oom_note(&self, _: &JobRecord, cg: &str, _: &OomSnapshot) -> Option<String> {
        self.kills.lock().expect("kill lock").get(cg).cloned()
    }

    fn own_cgroup(&self) -> Result<String> {
        let all = ptable::snapshot()?;
        match ptable::runner_of(&all, std::process::id() as i32)? {
            Some((pid, _)) => Ok(format!("{CG_PREFIX}{pid}")),
            None => Ok(format!("{CG_PREFIX}none")),
        }
    }

    fn watch(&self, rec: &JobRecord, cg: &str) -> Option<String> {
        let read = || -> Result<Option<String>> {
            let pid = pid_of(cg)?;
            let all = ptable::snapshot()?;
            let held = Self::tree_held(&all, pid)?;
            let peak = self.note_peak(cg, held);
            let Some((limit, text)) = self.limit_of(rec)? else { return Ok(None) };
            if held <= limit {
                return Ok(None);
            }
            // `peak` is of sampled held memory here: it holds no page cache
            let facts = oom::KillFacts { peak: Some(oom::PeakBytes(peak)), limit: oom::own_limit(Some(&text)), ceiling: oom::admissible(self.jobs_cap()), ..Default::default() };
            let note = format!(
                "{}: the runner stopped the job, whose processes held {} over its limit (limit: --mem {text}){}",
                oom::OOM_NOTE,
                oom::gb(held),
                oom::oom_hint(&facts, &[])
            );
            self.kills.lock().expect("kill lock").insert(cg.to_string(), note.clone());
            Ok(Some(note))
        };
        match read() {
            Ok(n) => n,
            Err(e) => {
                fallback::used("memory watch of a job", e, "no reading this round");
                None
            }
        }
    }

    fn reap_orphans(&self, keep: u32) -> Result<()> {
        reap_orphans_os(keep)
    }

    fn final_peak(&self) -> Option<u64> {
        // the largest resident size of any process this runner has waited for: the true peak of a job too short for the samples
        // SAFETY: `getrusage` fills the struct it is given and reads nothing else.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) };
        if rc != 0 {
            return None;
        }
        let max = ru.ru_maxrss.max(0) as u64;
        // Linux counts kilobytes, macOS bytes
        Some(if cfg!(target_os = "macos") { max } else { max * 1024 })
    }

    fn cleanup(&self, cg: &str) -> Result<Vec<Survivor>> {
        let pid = pid_of(cg)?;
        survivors::kill_all(&|| Ok(ptable::descendants(&ptable::snapshot()?, pid)), &reap_children)
    }
}

/// Collect the exit status of every child that has ended (orphans of the command that the subreaper runner inherited).
fn reap_children() -> Result<()> {
    loop {
        match rustix::process::wait(rustix::process::WaitOptions::NOHANG) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            // fallback: no child left to collect is the state this loop aims for
            Err(rustix::io::Errno::CHILD) => return Ok(()),
            Err(e) => return Err(Error::Other(format!("waitpid: {e}"))),
        }
    }
}

/// Collect the exit status of every orphan the runner adopted that has ended, leaving the command (`keep`) to its own waiter.
/// Peeks with `WNOWAIT`, so the command's status is never taken.
#[cfg(target_os = "linux")]
fn reap_orphans_os(keep: u32) -> Result<()> {
    loop {
        // SAFETY: `waitid` fills the struct it is given; `si_pid` is read only after it returned 0.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            // fallback: no child left to collect is the state this loop aims for
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Ok(());
            }
            return Err(Error::Other(format!("waitid: {e}")));
        }
        let pid = unsafe { info.si_pid() };
        if pid == 0 || pid as u32 == keep {
            return Ok(());
        }
        match rustix::process::waitpid(Some(pid_arg(pid)?), rustix::process::WaitOptions::NOHANG) {
            Ok(_) => {}
            Err(e) => return Err(Error::Other(format!("waitpid {pid}: {e}"))),
        }
    }
}

/// macOS runners adopt no orphans, so there is nothing to collect.
#[cfg(not(target_os = "linux"))]
fn reap_orphans_os(_keep: u32) -> Result<()> {
    Ok(())
}

impl Posix {
    /// Signal every process of the job's tree except the runner (the runner keeps recording while the job is paused).
    fn signal_tree(&self, id: &str, sig: Signal) -> Result<()> {
        let r = self.read_runner(id)?.ok_or_else(|| Error::Other(format!("{id} has no runner (no {})", self.pid_file(id).display())))?;
        // a second pass catches a process the command started while the first signals went out
        for _ in 0..2 {
            let all = ptable::snapshot()?;
            if Self::alive(&r, &all).is_none() {
                return Err(Error::Other(format!("{id}: the runner (pid {}) is gone", r.pid)));
            }
            for pid in ptable::descendants(&all, r.pid) {
                signal(pid, sig)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgroup_text_names_the_runner_pid() {
        assert_eq!(pid_of("posix:123").unwrap(), 123);
        assert!(pid_of("/user.slice/x.service").is_err());
        assert!(pid_of("posix:none").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_memory_a_survivor_holds_stays_counted_until_it_is_gone() {
        let dir = crate::core::testutil::scratch("posix_survivor_mem").display().to_string();
        let cfg = Config::parse(None, "t", &|n| match n {
            "HOME" => Some(dir.clone()),
            "JOBS_STATE" => Some(dir.clone()),
            _ => None,
        })
        .unwrap();
        let state = cfg.state();
        state.ensure_dirs().unwrap();
        let be = Posix::new(cfg, "c".into(), "e".into(), "jobrs-test-");
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        let start = ptable::snapshot().unwrap().into_iter().find(|p| p.pid == pid).unwrap().start;
        let mut r = JobRecord::from_value(serde_json::json!({"id": "1217-120000-aa01", "state": "done", "survivors": [{"pid": pid, "start": start, "name": "sleep"}]})).unwrap();
        let g = state.lock_db().unwrap();
        state.write_job(&g, &mut r).unwrap();
        drop(g);
        assert!(be.jobs_held().unwrap() > 0, "a survivor's memory is counted");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(be.jobs_held().unwrap(), 0);
    }

    /// The kernel answers "no such process" (ESRCH), not "no such file", for the memory of one that has ended and is not reaped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_ended_after_the_table_was_read_holds_nothing() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let p = ptable::snapshot().unwrap().into_iter().find(|p| p.pid == child.id() as i32).unwrap();
        child.kill().unwrap();
        while !ptable::snapshot().unwrap().iter().any(|q| q.pid == p.pid && ptable::is_zombie(q)) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Posix::held_now(&p).unwrap(), 0);
        child.wait().unwrap();
    }

    /// Process 1's memory map is for root only, as that of a root child a job left behind.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_whose_memory_may_not_be_read_counts_its_resident_size() {
        if rustix::process::getuid().is_root() {
            eprintln!("skipped: root may read every process");
            return;
        }
        let p = ptable::snapshot().unwrap().into_iter().find(|p| p.pid == 1).unwrap();
        assert_eq!(Posix::held_now(&p).unwrap(), p.rss);
    }

    #[test]
    fn a_signal_to_a_gone_process_is_fine_and_a_bad_pid_is_an_error() {
        // pid 2^22 is above the default pid limit of Linux (32768; 4194304 at most), so no process has it
        signal(4_194_303, Signal::CONT).unwrap();
        assert!(signal(0, Signal::CONT).is_err());
    }
}
