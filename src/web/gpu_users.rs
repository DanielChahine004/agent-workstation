//! Who has the GPU open (job.py `gpu_procs` and the `gusers` block of `Sampler.status`, 12807-12827): managed jobs, matched by
//! cgroup, and other processes, by project. WSL reports who has the GPU open, not how much each one uses.

use crate::cli::ctx::Ctx;
use crate::cli::status::{jobs_slice_name, proc_detail};
use crate::core::record::JobRecord;
use crate::core::{Error, Result};
use crate::run::gpu::parse_pids;
use crate::run::proc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// `nvidia-smi` is slow, so a reading is reused this long.
const PIDS_MAX_AGE_S: f64 = 2.0;
/// After a failed `nvidia-smi` (it can stall for seconds under WSL) the next try waits this long, so the sampler is not held 4 s every 2 s.
const PIDS_RETRY_S: f64 = 30.0;

#[derive(Debug, Clone, PartialEq)]
pub struct GpuUser {
    pub pid: u32,
    /// The managed job holding the GPU, if any.
    pub job: Option<String>,
    pub project: String,
    pub name: String,
}

impl GpuUser {
    pub fn to_json(&self) -> Value {
        json!({"pid": self.pid, "job": self.job, "project": self.project, "name": self.name})
    }
}

/// The processes with the GPU open, at most [`PIDS_MAX_AGE_S`] old.
#[derive(Default)]
pub struct GpuPids {
    cache: Option<(f64, Vec<u32>)>,
    /// When the last read failed and why.
    failed: Option<(f64, String)>,
}

impl GpuPids {
    /// `nvidia-smi --query-compute-apps=pid`. A failing `nvidia-smi` is an error: who has the GPU is then unknown, not nobody. The error is
    /// kept for [`PIDS_RETRY_S`], so a stalled `nvidia-smi` is not started again at every sample.
    pub fn read(&mut self, now: f64) -> Result<Vec<u32>> {
        self.read_with(now, || {
            // The WSL build of nvidia-smi lives outside PATH.
            let smi = if Path::new("/usr/lib/wsl/lib/nvidia-smi").exists() { "/usr/lib/wsl/lib/nvidia-smi" } else { "nvidia-smi" };
            let o = proc::run(Command::new(smi).args(["--query-compute-apps=pid", "--format=csv,noheader"]), Some(Duration::from_secs(4)))?;
            if !o.succeeded() {
                return Err(Error::Other(format!("nvidia-smi failed: {}", o.stderr.trim())));
            }
            parse_pids(&o.stdout)
        })
    }

    fn read_with(&mut self, now: f64, run: impl FnOnce() -> Result<Vec<u32>>) -> Result<Vec<u32>> {
        if let Some((t, v)) = &self.cache {
            if now - t < PIDS_MAX_AGE_S {
                return Ok(v.clone());
            }
        }
        if let Some((t, why)) = &self.failed {
            if now - t < PIDS_RETRY_S {
                return Err(Error::Other(why.clone()));
            }
        }
        match run() {
            Ok(v) => {
                self.cache = Some((now, v.clone()));
                self.failed = None;
                Ok(v)
            }
            Err(e) => {
                self.failed = Some((now, e.to_string()));
                Err(e)
            }
        }
    }
}

/// The users of the GPU among `pids`. `cgroup_of` reads a process's cgroup path (None: the process is gone and is left out);
/// `detail` gives its command line and project (None: gone or unreadable: shown as project `(other)`).
pub fn users(
    pids: &[u32],
    jobs: &[JobRecord],
    cgroup_of: &dyn Fn(u32) -> Option<String>,
    detail: &dyn Fn(u32) -> Option<(String, Option<String>)>,
) -> Vec<GpuUser> {
    let live: HashMap<&str, &JobRecord> = jobs.iter().filter(|j| j.is_live()).filter_map(|j| j.str("cgroup").filter(|c| !c.is_empty()).map(|c| (c, j))).collect();
    let mut out = Vec::new();
    for &pid in pids {
        let Some(cg) = cgroup_of(pid) else { continue };
        match live.get(cg.as_str()) {
            Some(j) => out.push(GpuUser {
                pid,
                job: Some(j.id().to_string()),
                // fallback: a record with no project or name shows empty text, as Python's None
                project: j.str("project").unwrap_or("").to_string(),
                // fallback: a record with no project or name shows empty text, as Python's None
                name: j.str("name").unwrap_or("").to_string(),
            }),
            None => {
                let d = detail(pid);
                // fallback: a process whose project is unknown is listed as (other), as Python
                let project = d.as_ref().and_then(|d| d.1.clone()).unwrap_or_else(|| "(other)".into());
                let cmd = d.map(|d| d.0).filter(|c| !c.trim().is_empty()).unwrap_or_else(|| "?".into()); // fallback: an unreadable command line shows as ?
                let first = cmd.split_whitespace().next().expect("the command is not blank");
                out.push(GpuUser { pid, job: None, project, name: first.rsplit('/').next().expect("rsplit yields one piece").to_string() });
            }
        }
    }
    out
}

/// The users of the GPU now, for the status: from `nvidia-smi` and `/proc`.
pub fn users_now(ctx: &Ctx, pids: &[u32], jobs: &[JobRecord]) -> Vec<GpuUser> {
    let jobs_cg = format!("/{}/", jobs_slice_name(ctx));
    users(
        pids,
        jobs,
        &|pid| {
            let p = format!("/proc/{pid}/cgroup");
            let text = crate::core::fallback::gone(std::fs::read_to_string(&p), "gpu user cgroup", Path::new(&p))?;
            // fallback: a cgroup line without :: is used whole, as Python's split
            Some(text.trim().split_once("::").map_or(text.trim(), |(_, r)| r).to_string())
        },
        &|pid| proc_detail(ctx, pid, &jobs_cg).map(|(_, cmd, project)| (cmd, project)),
    )
}

/// Mark each job holding the GPU, and how many owners share it (`gpu_open`, `gpu_sharers`).
pub fn mark_jobs(jobs: &mut [JobRecord], users: &[GpuUser]) {
    // fallback: a process outside any job is its own owner by pid
    let sharers: std::collections::HashSet<String> = users.iter().map(|u| u.job.clone().unwrap_or_else(|| u.pid.to_string())).collect();
    for j in jobs.iter_mut() {
        if users.iter().any(|u| u.job.as_deref() == Some(j.id())) {
            j.set("gpu_open", true);
            j.set("gpu_sharers", sharers.len() as i64);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_reading_is_kept_for_a_while_and_the_next_good_one_clears_it() {
        let mut g = GpuPids::default();
        let calls = std::cell::Cell::new(0);
        let fail = || {
            calls.set(calls.get() + 1);
            Err(Error::Other("nvidia-smi gave `[N/A]` where a pid was expected".into()))
        };
        assert!(g.read_with(100.0, fail).is_err());
        assert!(g.read_with(110.0, || panic!("a retry inside the wait would hold the sampler 4 s again")).unwrap_err().to_string().contains("[N/A]"));
        assert_eq!(calls.get(), 1);
        assert_eq!(g.read_with(131.0, || Ok(vec![7])).unwrap(), [7]);
        assert_eq!(g.read_with(132.0, || panic!("reused")).unwrap(), [7]);
    }

    use super::*;

    fn rec(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    #[test]
    fn a_managed_job_is_matched_by_cgroup_and_others_by_project() {
        let jobs = vec![
            rec(r#"{"id":"a","state":"running","cgroup":"/jobs.slice/p/job-a.service","project":"alpha","name":"train"}"#),
            rec(r#"{"id":"b","state":"done","cgroup":"/jobs.slice/p/job-b.service","project":"beta","name":"old"}"#), // not live: not matched
        ];
        let cg = |p: u32| match p {
            10 => Some("/jobs.slice/p/job-a.service".to_string()),
            11 => Some("/jobs.slice/p/job-b.service".to_string()),
            12 => Some("/user.slice/x".to_string()),
            13 => Some("/user.slice/y".to_string()),
            _ => None, // 14: gone
        };
        let detail = |p: u32| match p {
            11 => Some(("/usr/bin/python3 run.py".to_string(), Some("beta".to_string()))),
            12 => Some(("blender --render".to_string(), None)),
            _ => None,
        };
        let u = users(&[10, 11, 12, 13, 14], &jobs, &cg, &detail);
        assert_eq!(
            u.iter().map(GpuUser::to_json).collect::<Vec<_>>(),
            [
                json!({"pid": 10, "job": "a", "project": "alpha", "name": "train"}),
                json!({"pid": 11, "job": null, "project": "beta", "name": "python3"}),
                json!({"pid": 12, "job": null, "project": "(other)", "name": "blender"}),
                json!({"pid": 13, "job": null, "project": "(other)", "name": "?"}),
            ]
        );
    }

    #[test]
    fn jobs_holding_the_gpu_are_marked_with_the_number_of_owners() {
        let mut jobs = vec![rec(r#"{"id":"a","state":"running"}"#), rec(r#"{"id":"c","state":"running"}"#)];
        let u = vec![
            GpuUser { pid: 1, job: Some("a".into()), project: "p".into(), name: "n".into() },
            GpuUser { pid: 2, job: Some("a".into()), project: "p".into(), name: "n".into() }, // the same job twice: one owner
            GpuUser { pid: 3, job: None, project: "(other)".into(), name: "x".into() },
        ];
        mark_jobs(&mut jobs, &u);
        assert_eq!(jobs[0].get("gpu_open"), Some(&json!(true)));
        assert_eq!(jobs[0].get("gpu_sharers"), Some(&json!(2))); // {job a, pid 3}
        assert_eq!(jobs[1].get("gpu_open"), None);
    }
}
