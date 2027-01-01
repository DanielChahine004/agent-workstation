//! A GPU job of this PC that starts without the user's OK (the idle runner's start: record `auto_started`, no `on`) waits while
//! the running CPU jobs together hold more than `[gpu] auto_start_max_cpu_mem` of measured memory. The reading is the one the
//! memory guard takes (`Backend::cgroup_held`: anon + shmem of the job's cgroup).

use super::backend::Backend;
use super::oom::gb;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::{Error, Result};
use std::time::Duration;

/// `[gpu] auto_start_max_cpu_mem`, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuMemMax(pub u64);

/// The default: a guess from one fault (a GPU run failed beside a CPU job holding about 18 GB).
pub const CPU_MEM_MAX_DEFAULT: CpuMemMax = CpuMemMax(12 << 30);

/// On the record while the job waits here: it is no waiter in the memory queue (`memcheck::waiters_ahead`).
pub const WAIT_KEY: &str = "gpu_auto_wait";

/// Whether the rule holds for this job. A start by hand (`job start`, a tap) sets no `auto_started`.
pub fn applies(rec: &JobRecord) -> bool {
    rec.bool("gpu") == Some(true) && rec.bool("auto_started") == Some(true) && rec.str("on").is_none_or(str::is_empty)
}

/// Why `id` may not start now, or None. A reading that fails is a reason to wait, never 0 bytes.
pub fn block(state: &State, be: &dyn Backend, id: &str, max: CpuMemMax) -> Result<Option<String>> {
    let unread = |job: &str, why: String| Ok(Some(format!("waits: the memory running jobs hold cannot be read: {job}: {why}")));
    let mut total = 0u64;
    for j in super::jobscan::runner_jobs(state, None)?.jobs {
        // a paused job still holds its memory; an `--on` job holds only its ssh client here
        let cpu_here = j.id() != id && matches!(j.state(), "running" | "paused") && j.bool("gpu") != Some(true) && j.str("on").is_none_or(str::is_empty);
        // a job paused while it waited has started nothing
        if !cpu_here || (j.state() == "paused" && j.f64("started").is_none()) {
            continue;
        }
        let Some(cg) = j.str("cgroup").filter(|c| !c.is_empty()) else { return unread(j.id(), "its record has no cgroup".into()) };
        match be.cgroup_held(cg) {
            Ok(n) => total += n,
            // the cgroup is gone: the job's processes ended, so they hold nothing
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return unread(j.id(), e.to_string()),
        }
    }
    Ok((total > max.0).then(|| format!("waits: running jobs hold {}, a GPU run starts under {}", gb(total), gb(max.0))))
}

/// Wait (state `waiting`, the reason in `mem_wait`) until [`block`] has none. False: a stop arrived.
pub fn wait(state: &State, be: &dyn Backend, id: &str, max: CpuMemMax, stopped: &dyn Fn() -> bool, pause: Duration) -> Result<bool> {
    loop {
        if stopped() {
            return Ok(false);
        }
        let why = block(state, be, id, max)?;
        let g = state.lock_db()?;
        let mut r = state.read_job(id)?;
        match why {
            Some(why) => {
                if r.str("mem_wait") != Some(why.as_str()) || r.state() == "starting" || r.state() == "queued" {
                    if r.state() != "paused" {
                        r.set("state", "waiting");
                    }
                    r.set("mem_wait", why);
                    r.set(WAIT_KEY, true);
                    state.write_job(&g, &mut r)?;
                }
            }
            None => {
                if r.contains(WAIT_KEY) {
                    r.remove(WAIT_KEY);
                    r.remove("mem_wait");
                    state.write_job(&g, &mut r)?;
                }
                return Ok(true);
            }
        }
        drop(g);
        std::thread::sleep(pause);
    }
}
