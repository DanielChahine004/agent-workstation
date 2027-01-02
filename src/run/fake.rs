//! A back-end with no system behind it, for in-process tests of the runner.

use super::backend::{Backend, JobStats, LaunchError, OomSnapshot};
use super::gpu::GpuProbe;
use super::memcheck::HeldBytes;
use super::survivors::Survivor;
use crate::core::record::JobRecord;
use crate::core::{Error, Result};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub struct Fake {
    pub cap: u64,
    pub held: AtomicU64,
    pub live: Mutex<Option<HashSet<String>>>,
    pub cgroup: String,
    pub prefix: String,
    /// Set: `launch` fails with an error that is not a refusal by systemd-run (it timed out, say).
    pub launch_other: std::sync::atomic::AtomicBool,
    /// Run once, inside the next `is_active`: what another command does between the guard's job list and its action.
    pub meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Run at every `jobs_cap`, which each memory reading asks: what happens to the job during one of its checks.
    pub at_jobs_cap: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// The machine's free memory (default: plenty).
    pub avail: AtomicU64,
    /// CPU time used per job id (usec); `stats` gives it as that job's reading.
    pub cg_cpu: Mutex<std::collections::HashMap<String, u64>>,
    /// Memory held per cgroup path (missing: 0); a path in `unreadable` makes the reading fail.
    pub cg_held: Mutex<std::collections::HashMap<String, u64>>,
    pub unreadable: Mutex<HashSet<String>>,
    /// Ids whose unit is active.
    pub active: Mutex<HashSet<String>>,
    /// Ids with a memory-kill note.
    pub oom: Mutex<std::collections::HashMap<String, String>>,
    /// `freeze:ID` and `thaw:ID`, in order.
    pub acts: Mutex<Vec<String>>,
    /// None: `reclaim` is refused, as under a slice with no swap. Some: it leaves the cgroup holding this much.
    pub reclaim_leaves: Mutex<Option<u64>>,
    /// `(cgroup, bytes asked, acts done before)` of each `reclaim`.
    pub reclaims: Mutex<Vec<(String, HeldBytes, Vec<String>)>>,
    /// Set: the jobs slice has no cgroup (`jobs_held_strict` fails).
    pub no_slice: std::sync::atomic::AtomicBool,
    /// The end-of-run cgroup readings `stats` gives (None: no reading).
    pub stats: Mutex<Option<JobStats>>,
    /// What `cleanup` says SIGKILL did not end.
    pub survivors: Mutex<Vec<Survivor>>,
    /// `MemoryMax` per job id (missing: unlimited).
    pub mem_max: Mutex<std::collections::HashMap<String, u64>>,
    /// Set: `set_unit_mem_max` fails.
    pub set_mem_fails: std::sync::atomic::AtomicBool,
    /// Set: once a limit has been set, the next read gives this instead.
    pub mem_readback: Mutex<Option<u64>>,
    /// Set: `note_command` fails, a runner error while the command runs.
    pub note_fails: std::sync::atomic::AtomicBool,
}

impl Fake {
    pub fn new() -> Fake {
        Fake { cap: 12 << 30, held: AtomicU64::new(0), avail: AtomicU64::new(64 << 30), cg_cpu: Default::default(), meanwhile: Default::default(), at_jobs_cap: Default::default(), live: Mutex::new(Some(HashSet::new())), cgroup: "/fake.slice/job-test.service".into(), prefix: "job-".into(), launch_other: Default::default(), cg_held: Default::default(), unreadable: Default::default(), active: Default::default(), oom: Default::default(), acts: Default::default(), no_slice: Default::default(), stats: Default::default(), survivors: Default::default(), mem_max: Default::default(), set_mem_fails: Default::default(), mem_readback: Default::default(), note_fails: Default::default(), reclaim_leaves: Default::default(), reclaims: Default::default() }
    }
}

impl Fake {
    /// What the jobs slice holds now.
    pub fn set_used(&self, b: u64) {
        self.held.store(b, Ordering::SeqCst);
    }
}

impl Backend for Fake {
    fn unit_prefix(&self) -> &str {
        &self.prefix
    }
    fn launch(&self, _: &JobRecord) -> std::result::Result<(), LaunchError> {
        if self.launch_other.load(Ordering::SeqCst) {
            return Err(LaunchError::Other(Error::Other("systemd-run timed out after 30 s".into())));
        }
        Err(LaunchError::Start("the fake back-end starts nothing".into()))
    }
    fn is_active(&self, id: &str) -> Result<bool> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        if let Some(f) = meanwhile {
            f();
        }
        Ok(self.active.lock().unwrap().contains(id))
    }
    fn live(&self) -> Result<HashSet<String>> {
        self.live.lock().unwrap().clone().ok_or_else(|| Error::Other("cannot list units".into()))
    }
    fn stop(&self, _: &str, _: Duration) -> Result<()> {
        Ok(())
    }
    fn unit_mem_max(&self, id: &str) -> Result<Option<u64>> {
        if self.acts.lock().unwrap().iter().any(|a| a.starts_with("memmax:")) {
            if let Some(n) = self.mem_readback.lock().unwrap().take() {
                return Ok(Some(n));
            }
        }
        Ok(self.mem_max.lock().unwrap().get(id).copied())
    }
    fn set_unit_mem_max(&self, id: &str, max: Option<u64>) -> Result<()> {
        if self.set_mem_fails.load(Ordering::SeqCst) {
            return Err(Error::Other("systemctl set-property: access denied".into()));
        }
        self.acts.lock().unwrap().push(format!("memmax:{id}:{max:?}"));
        let mut m = self.mem_max.lock().unwrap();
        match max {
            Some(n) => m.insert(id.to_string(), n),
            None => m.remove(id),
        };
        Ok(())
    }
    fn freeze(&self, id: &str) -> Result<()> {
        self.acts.lock().unwrap().push(format!("freeze:{id}"));
        Ok(())
    }
    fn thaw(&self, id: &str) -> Result<()> {
        self.acts.lock().unwrap().push(format!("thaw:{id}"));
        Ok(())
    }
    fn reclaim(&self, cg: &str, bytes: HeldBytes) -> Result<()> {
        self.reclaims.lock().unwrap().push((cg.to_string(), bytes, self.acts.lock().unwrap().clone()));
        match *self.reclaim_leaves.lock().unwrap() {
            Some(left) => {
                self.cg_held.lock().unwrap().insert(cg.to_string(), left);
                Ok(())
            }
            None => Err(Error::Other("memory.swap.max is 0".into())),
        }
    }
    fn stats(&self, rec: &JobRecord) -> Option<JobStats> {
        if let Some(c) = self.cg_cpu.lock().unwrap().get(rec.id()) {
            return Some(JobStats { cpu_usec: *c, mem: None, mem_peak: None, held: None, pids: None, runnable: None, io: None, cpu_some_usec: None, cpu_full_usec: None });
        }
        self.stats.lock().unwrap().clone()
    }
    fn jobs_cap(&self) -> Result<u64> {
        if let Some(f) = self.at_jobs_cap.lock().unwrap().as_mut() {
            f();
        }
        Ok(self.cap)
    }
    fn mem_avail(&self) -> Result<u64> {
        Ok(self.avail.load(Ordering::SeqCst))
    }
    fn jobs_held(&self) -> Result<u64> {
        Ok(self.held.load(Ordering::SeqCst))
    }
    fn ensure_jobs_slice(&self) -> Result<()> {
        self.no_slice.store(false, Ordering::SeqCst);
        self.acts.lock().unwrap().push("start-slice".into());
        Ok(())
    }
    fn jobs_held_strict(&self) -> Result<u64> {
        if self.no_slice.load(Ordering::SeqCst) {
            return Err(Error::Other("jobs.slice has no cgroup, so its memory cannot be read".into()));
        }
        self.jobs_held()
    }
    fn cgroup_held(&self, cg: &str) -> Result<u64> {
        if self.unreadable.lock().unwrap().contains(cg) {
            return Err(Error::Other(format!("{cg}: memory.stat is unreadable")));
        }
        // fallback: test double: a cgroup the test did not set holds 0
        Ok(self.cg_held.lock().unwrap().get(cg).copied().unwrap_or(0))
    }
    fn oom_snapshot(&self, _: &str) -> OomSnapshot {
        OomSnapshot::default()
    }
    fn oom_note(&self, rec: &JobRecord, _: &str, _: &OomSnapshot) -> Option<String> {
        self.oom.lock().unwrap().get(rec.id()).cloned()
    }
    fn oom_killed(&self, rec: &JobRecord) -> Option<String> {
        self.oom.lock().unwrap().get(rec.id()).cloned()
    }
    fn own_cgroup(&self) -> Result<String> {
        Ok(self.cgroup.clone())
    }
    fn cleanup(&self, _: &str) -> Result<Vec<Survivor>> {
        self.acts.lock().unwrap().push("cleanup".into());
        Ok(self.survivors.lock().unwrap().clone())
    }
    fn note_command(&self, _: &str, _: u32) -> Result<()> {
        if self.note_fails.load(Ordering::SeqCst) {
            return Err(Error::Other("cannot note the command".into()));
        }
        Ok(())
    }
}

/// A GPU probe whose answer the test sets.
/// `.1` set: the probe fails with that text. `.3` set: the utilisation reading alone fails, so a `--gpu` job can still start.
/// The GPU probe of the tests: the processes with the GPU open, an error to give, and the utilisation to report (percent).
pub struct Probe(pub Mutex<Vec<String>>, pub Mutex<Option<String>>, pub Mutex<Option<f64>>, pub Mutex<Option<String>>);

impl GpuProbe for Probe {
    fn others(&self) -> Result<Vec<String>> {
        if let Some(e) = self.1.lock().unwrap().clone() {
            return Err(Error::Other(e));
        }
        Ok(self.0.lock().unwrap().clone())
    }
    fn util(&self) -> Result<Option<f64>> {
        if let Some(e) = self.1.lock().unwrap().clone().or_else(|| self.3.lock().unwrap().clone()) {
            return Err(Error::Other(e));
        }
        Ok(*self.2.lock().unwrap())
    }
}
