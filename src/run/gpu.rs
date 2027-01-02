//! The GPU queue rule (job.py:13505-13525): first come, first served on `gpu.lock`, and wait while a process outside the queue
//! has the GPU open.

use super::backend::Backend;
use super::survivors;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use super::jobscan::runner_jobs;
use crate::core::state::{FileLock, State};
use crate::core::{Error, Result};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Id of the job whose turn it is: the one queued longest among `--gpu` jobs in `starting` or `queued`; `me` if none.
/// Python: `min(waiting, key=queued_at or submitted or 0)`, the first of equals.
pub fn head_of_queue(jobs: &[JobRecord], me: &str) -> String {
    // fallback: a job with no queue time sorts by its submit time, as Python
    let key = |j: &JobRecord| j.f64("queued_at").filter(|x| *x != 0.0).or_else(|| j.f64("submitted").filter(|x| *x != 0.0)).unwrap_or(0.0);
    jobs.iter()
        .filter(|j| j.bool("gpu") == Some(true) && matches!(j.state(), "starting" | "queued"))
        .min_by(|a, b| key(a).total_cmp(&key(b)))
        .map(|j| j.id().to_string())
        // fallback: a holder with no name shows as this job
        .unwrap_or_else(|| me.to_string())
}

/// Who else has the GPU open.
pub trait GpuProbe {
    /// One text per process with the GPU open (`project, pid N` / `... (outside the manager)`); empty = free.
    fn others(&self) -> Result<Vec<String>>;
    /// The GPU's utilisation now, in percent; None when the machine has no `nvidia-smi`. A reading that fails is an error.
    fn util(&self) -> Result<Option<f64>>;
}

/// Everything that has the GPU open: what a `--gpu` job of `jobs` left behind, then what the probe sees.
pub fn users(probe: &dyn GpuProbe, jobs: &[JobRecord]) -> Result<Vec<String>> {
    let mut v = left_over(jobs)?;
    v.extend(probe.others()?);
    Ok(v)
}

/// The processes that outlived their `--gpu` job; only those may still hold the GPU.
fn left_over(jobs: &[JobRecord]) -> Result<Vec<String>> {
    let of_gpu_jobs: Vec<JobRecord> = jobs.iter().filter(|j| j.bool("gpu") == Some(true)).cloned().collect();
    Ok(survivors::alive(&of_gpu_jobs)?
        .into_iter()
        .map(|(job, s, _)| format!("{}, pid {} (left by job {job}: {})", s.name, s.pid, survivors::how_to_free(&job, std::slice::from_ref(&s))))
        .collect())
}

/// `nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits` output -> the first GPU's utilisation in percent.
pub fn parse_util(text: &str) -> Result<f64> {
    let l = text.lines().next().ok_or_else(|| Error::Other("nvidia-smi printed no utilisation".into()))?.trim();
    l.parse::<f64>().map_err(|_| Error::Other(format!("nvidia-smi gave `{l}` where a utilisation was expected")))
}

/// The `nvidia-smi` to run: the one on PATH, else the WSL one, which a service's PATH does not include.
pub fn smi() -> std::path::PathBuf {
    let on_path = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("nvidia-smi")).find(|f| f.is_file()));
    let wsl = Path::new("/usr/lib/wsl/lib/nvidia-smi");
    match on_path {
        Some(p) => p,
        None if wsl.exists() => wsl.into(),
        // not installed: running it says so
        None => "nvidia-smi".into(),
    }
}

/// Reads the compute processes from `nvidia-smi`. A machine where it cannot run is an error, not "free".
pub struct NvidiaSmi {
    /// Which processes count as managed: those in the jobs slice (`Systemd`), or those below a runner (`Posix`).
    jobs_slice: Option<String>,
    project_roots: Vec<std::path::PathBuf>,
}

impl NvidiaSmi {
    pub fn new(cfg: &Config, jobs_slice: &str) -> Self {
        NvidiaSmi { jobs_slice: Some(jobs_slice.to_string()), project_roots: cfg.project_roots.clone() }
    }

    /// For the `Posix` back-end: a process is managed when a `job _exec` runner is among its ancestors.
    pub fn posix(cfg: &Config) -> Self {
        NvidiaSmi { jobs_slice: None, project_roots: cfg.project_roots.clone() }
    }
}

/// `nvidia-smi --query-compute-apps=pid --format=csv,noheader` output -> pids. Empty output is no process. A line that is not
/// a pid (`No devices were found`, `[N/A]`) is an error: the GPU's state is unknown, not free.
pub fn parse_pids(text: &str) -> Result<Vec<u32>> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().map_err(|_| Error::Other(format!("nvidia-smi gave `{l}` where a pid was expected"))))
        .collect()
}

impl GpuProbe for NvidiaSmi {
    fn others(&self) -> Result<Vec<String>> {
        let o = super::proc::run(Command::new(smi()).args(["--query-compute-apps=pid", "--format=csv,noheader"]), Some(Duration::from_secs(4)))?;
        if !o.succeeded() {
            return Err(Error::Other(format!("nvidia-smi failed: {}", o.stderr.trim())));
        }
        parse_pids(&o.stdout)?.into_iter().map(|pid| self.describe(pid)).collect()
    }

    fn util(&self) -> Result<Option<f64>> {
        let o = match super::proc::run(Command::new(smi()).args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"]), Some(Duration::from_secs(4))) {
            Ok(o) => o,
            // no nvidia-smi on the machine: no GPU to read
            Err(Error::Other(m)) if m.contains("No such file") => return Ok(None),
            Err(e) => return Err(e),
        };
        if !o.succeeded() {
            return Err(Error::Other(format!("nvidia-smi failed: {}", o.stderr.trim())));
        }
        parse_util(&o.stdout).map(Some)
    }
}

impl NvidiaSmi {
    fn describe(&self, pid: u32) -> Result<String> {
        let managed = match &self.jobs_slice {
            Some(slice) => {
                // fallback: the process vanished while it was listed; it shows with no cgroup or folder
                let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
                cg.contains(&format!("/{slice}/"))
            }
            None => super::ptable::runner_of(&super::ptable::snapshot()?, pid as i32)?.is_some(),
        };
        // fallback: the process vanished while it was listed; it shows with no cgroup or folder
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap_or_default();
        let project = self
            .project_roots
            .iter()
            // fallback: a directory outside every project root belongs to no project
            .find_map(|r| cwd.strip_prefix(r).ok().and_then(|p| p.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned()));
        Ok(describe_proc(project.as_deref(), managed, pid))
    }
}

pub fn describe_proc(project: Option<&str>, managed: bool, pid: u32) -> String {
    // fallback: a process with no project shows ?
    format!("{}{}, pid {pid}", project.unwrap_or("?"), if managed { "" } else { " (outside the manager)" })
}

pub enum Turn {
    /// The lock is ours; hold it until the job ends.
    Taken(FileLock),
    /// A stop arrived while queued.
    Stopped,
}

/// Wait for the GPU. Records `queued` and `queued_at`; the caller has set `cgroup` and `unit_pid` already or does so with
/// `mark`. While head of the queue and holding the lock, a process outside the queue with the GPU open releases the lock and
/// is shown as `gpu_wait`.
pub fn wait_for_gpu(
    state: &State,
    be: &dyn Backend,
    probe: &dyn GpuProbe,
    id: &str,
    mark: &dyn Fn(&mut JobRecord),
    stopped: &dyn Fn() -> bool,
    pause: Duration,
) -> Result<Turn> {
    state.update_job(id, |r| {
        r.set("state", "queued");
        // kept when set: a runner that moved to an updated binary queues again and keeps its place
        if r.f64("queued_at").is_none() {
            r.set("queued_at", crate::core::when::now());
        }
        mark(r);
    })?;
    let lock_path = state.gpu_lock_path();
    loop {
        if stopped() {
            return Ok(Turn::Stopped);
        }
        let mut jobs = runner_jobs(state, None)?.jobs;
        super::control::reconcile(state, be, &mut jobs)?;
        if head_of_queue(&jobs, id) == id {
            if let Some(lock) = FileLock::try_acquire(&lock_path)? {
                // read again under the lock: a runner names what outlived SIGKILL before it gives the lock back
                let mut left = left_over(&runner_jobs(state, None)?.jobs)?;
                let others = match probe.others() {
                    Ok(o) => {
                        left.extend(o);
                        left
                    }
                    Err(e) => {
                        // The GPU's state is unknown: stay queued and look again, never start on a guess and never fail the job.
                        drop(lock);
                        crate::core::fallback::used("GPU check", &e, "waiting in the queue and retrying");
                        let msg = format!("GPU check failed, retrying: {e}");
                        if state.read_job(id)?.str("gpu_wait") != Some(msg.as_str()) {
                            state.update_job(id, |r| r.set("gpu_wait", msg.clone()))?;
                        }
                        std::thread::sleep(pause);
                        continue;
                    }
                };
                if others.is_empty() {
                    if state.read_job(id)?.get("gpu_wait").is_some_and(|v| !v.is_null()) {
                        state.update_job(id, |r| r.set("gpu_wait", serde_json::Value::Null))?;
                    }
                    return Ok(Turn::Taken(lock));
                }
                drop(lock);
                let msg = format!("GPU in use by {}", others.join("; "));
                if state.read_job(id)?.str("gpu_wait") != Some(msg.as_str()) {
                    state.update_job(id, |r| r.set("gpu_wait", msg.clone()))?;
                }
            }
        }
        std::thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utilisation_reading() {
        // `nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits` prints one number per GPU
        assert_eq!(parse_util("50\n").unwrap(), 50.0);
        assert_eq!(parse_util(" 7 \n3\n").unwrap(), 7.0);
        assert!(parse_util("").is_err() && parse_util("[N/A]\n").is_err());
    }

    fn j(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    #[test]
    fn head_is_the_longest_queued_gpu_job() {
        let jobs = [
            j(r#"{"id":"c","state":"queued","gpu":true,"queued_at":300.0,"submitted":1.0}"#),
            j(r#"{"id":"a","state":"queued","gpu":true,"queued_at":100.0,"submitted":9.0}"#),
            j(r#"{"id":"b","state":"starting","gpu":true,"submitted":200.0}"#),
            j(r#"{"id":"cpu","state":"queued","gpu":false,"queued_at":1.0}"#),
            j(r#"{"id":"run","state":"running","gpu":true,"queued_at":1.0}"#),
        ];
        assert_eq!(head_of_queue(&jobs, "c"), "a");
        assert_eq!(head_of_queue(&jobs[1..2], "zz"), "a");
        assert_eq!(head_of_queue(&jobs[3..], "me"), "me"); // nobody queued: me
    }

    #[test]
    fn first_of_equals_wins() {
        let jobs = [
            j(r#"{"id":"x","state":"queued","gpu":true,"queued_at":5.0}"#),
            j(r#"{"id":"y","state":"queued","gpu":true,"queued_at":5.0}"#),
        ];
        assert_eq!(head_of_queue(&jobs, "y"), "x");
    }

    #[test]
    fn pids_and_words() {
        assert_eq!(parse_pids("123\n456\n").unwrap(), [123, 456]);
        assert!(parse_pids("").unwrap().is_empty());
        // review finding: these were read as "GPU free"
        for bad in ["No devices were found", "[N/A]\n", "12\n[N/A]\n"] {
            assert!(parse_pids(bad).unwrap_err().to_string().contains("pid"), "{bad}");
        }
        assert_eq!(describe_proc(Some("sim"), true, 7), "sim, pid 7");
        assert_eq!(describe_proc(None, false, 7), "? (outside the manager), pid 7");
    }
}
