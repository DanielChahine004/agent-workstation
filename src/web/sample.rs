//! One sample of the machine and the jobs, as the status JSON holds it before a request adds its own parts (job.py
//! `Sampler.status` and the server's `sample()`): machine block, history, headline, `auto_held`.

use super::idle::{Decision, IdleRunner, Load};
use super::labels::{headline, held_chips, last_log_line};
use crate::agents::scan::Agents;
use crate::agents::status::job_owner_now;
use crate::cli::cores::Rates;
use crate::cli::ctx::{Ctx, Res};
use crate::cli::held::{auto_held_get, disk_getter};
use crate::cli::status::{warn_note, status_with, to_json, GpuCache, Status};
use crate::core::state::SharedJobs;
use crate::core::fallback;
use crate::core::record::{JobRecord, JobState};
use crate::core::Error;
use super::gpu_users::{self, GpuPids, GpuUser};
use super::machine::Storage;
use super::analytics::Analytics;
use super::vpn::Vpn;
use crate::run::preflight::disk_problem;
use std::sync::Arc;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};

const OUTSIDE: &str = "(outside)";
const HISTORY_KEEP: usize = 600;
const MIB: f64 = 1_048_576.0;
const MEM_TTL_S: f64 = 5.0;

/// The latest sample and what carries over from one sample to the next.
pub struct Sampler {
    hist: VecDeque<Value>,
    /// `(taken at, jobs memory in use, cap)`: asking systemd costs a process start, so the reading is at most `MEM_TTL_S` old.
    mem: Option<(f64, Value, u64)>,
    /// A finished job's log no longer changes: its last telling line is read once.
    fail_lines: HashMap<String, String>,
    pub idle: IdleRunner,
    /// The job records as last read: a file caught half-written keeps its last good copy.
    jobs: SharedJobs,
    /// Disks and scans (stage 5, part G).
    storage: Arc<Storage>,
    gpu_pids: GpuPids,
    gpu: GpuCache,
    /// The age of another tool's history file (`analytics_history`).
    analytics: Analytics,
    /// The VPN reader, when this server runs one.
    pub vpn: Option<Arc<Vpn>>,
}

pub struct Sample {
    /// The whole status object (no per-request parts).
    pub v: Map<String, Value>,
    pub t: f64,
    /// The sample's CPU rates, for `GET /api/cores` (`job ls`, `job top`).
    pub rates: Rates,
    pub decision: Decision,
}

fn round_to(x: f64, nd: i32) -> f64 {
    let m = 10f64.powi(nd);
    (x * m).round_ties_even() / m
}

/// Python's `pack` in `owner_breakdown`: owners under 1 % of the whole are left out; largest first.
fn pack(d: Vec<(String, f64)>, total: f64, nd: i32) -> Vec<(String, f64)> {
    let floor = total / 100.0;
    let mut v: Vec<(String, f64)> = d.into_iter().filter(|(_, x)| *x >= floor && *x > 0.0).map(|(k, x)| (k, round_to(x, nd))).collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable, as Python's sorted
    v
}

fn map_of(v: Vec<(String, f64)>, as_int: bool) -> Value {
    Value::Object(v.into_iter().map(|(k, x)| (k, if as_int { json!(x as i64) } else { json!(x) })).collect())
}

/// Who is using the machine right now: `cpu_by` {project: cores}, `mem_by` {project: bytes}, `gpu_by` {project: %}. Managed
/// jobs count under their project; everything else is `(outside)`.
fn owner_breakdown(st: &Status, gpu_users: &[GpuUser]) -> Map<String, Value> {
    let m = &st.machine;
    let ncpu = m.ncpu.max(1) as f64;
    let mut cpu: Vec<(String, f64)> = st.projects.iter().filter(|p| p.cpu_now != 0).map(|p| (p.project.clone(), p.cpu_now as f64 / 100.0)).collect();
    let out = (m.cpu_busy / 100.0 * ncpu - cpu.iter().map(|c| c.1).sum::<f64>()).max(0.0);
    if out > 0.0 {
        cpu.push((OUTSIDE.into(), out));
    }
    let mut by = Map::new();
    by.insert("cpu_by".into(), map_of(pack(cpu, ncpu, 2), false));
    if m.mem_total != 0 {
        let mut mem: Vec<(String, f64)> = st.projects.iter().filter(|p| p.mem != 0).map(|p| (p.project.clone(), p.mem as f64)).collect();
        let out = (m.mem_total as f64 - m.mem_avail as f64 - mem.iter().map(|c| c.1).sum::<f64>()).max(0.0);
        if out > 0.0 {
            mem.push((OUTSIDE.into(), out));
        }
        let rounded = pack(mem, m.mem_total as f64, 0).into_iter().map(|(k, v)| (k, (v / MIB).round_ties_even() * MIB)).collect();
        by.insert("mem_by".into(), map_of(rounded, true));
    }
    if let Some(g) = &m.gpu {
        // WSL cannot split GPU use between processes: the owners (managed jobs by project, anything else as `(outside)`) share the figure equally
        let owners: std::collections::BTreeSet<String> = gpu_users.iter().map(|u| if u.job.is_some() { u.project.clone() } else { OUTSIDE.to_string() }).collect();
        let owners: Vec<String> = if owners.is_empty() { vec![OUTSIDE.to_string()] } else { owners.into_iter().collect() };
        let share = g.util as f64 / owners.len() as f64;
        let gb = if g.util != 0 { pack(owners.into_iter().map(|o| (o, share)).collect(), 100.0, 1) } else { vec![] };
        by.insert("gpu_by".into(), map_of(gb, false));
    }
    by
}

/// `/proc/pressure/memory` "full" 60 s average in %; null where the kernel has no pressure file.
fn psi_full() -> Res<Value> {
    let p = std::path::Path::new("/proc/pressure/memory");
    let text = match std::fs::read_to_string(p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(e) => return Err(Error::io("read", p, e).into()),
    };
    let line = text.lines().find(|l| l.starts_with("full ")).ok_or_else(|| Error::Other(format!("{}: no `full` line", p.display())))?;
    let v = line.split_whitespace().find_map(|kv| kv.strip_prefix("avg60=")).ok_or_else(|| Error::Other(format!("{}: no avg60 in {line:?}", p.display())))?;
    let avg: f64 = v.parse().map_err(|e| Error::Other(format!("{}: avg60 {v:?} is not a number: {e}", p.display())))?;
    Ok(json!(avg))
}

impl Sampler {
    pub fn new(now: f64, storage: Arc<Storage>, jobs: SharedJobs) -> Self {
        Sampler { hist: VecDeque::new(), mem: None, fail_lines: HashMap::new(), idle: IdleRunner::new(now), jobs, storage, gpu_pids: GpuPids::default(), gpu: GpuCache::default(), analytics: Analytics::default(), vpn: None }
    }

    /// Read the machine and jobs once.
    pub fn sample(&mut self, ctx: &Ctx, agents: &Agents) -> Res<Sample> {
        let mut st = status_with(ctx, &mut self.jobs, Some(&mut self.gpu))?;
        let now = st.t;
        let disks = self.storage.disks()?;
        // who has the GPU open: managed jobs by cgroup, other processes by project (no GPU, no users)
        // A failing `nvidia-smi` (non-zero exit, over 4 s, text that is no pid) leaves the list empty and says why in `gpu_users_error`;
        // job.py returned [] for it silently. The rest of the sample stands.
        let (gpu_users, gpu_users_error): (Vec<GpuUser>, Option<String>) = if st.machine.gpu.is_some() {
            match self.gpu_pids.read(now) {
                Ok(pids) => (gpu_users::users_now(ctx, &pids, &st.jobs), None),
                Err(e) => {
                    fallback::used_once("gpu users", "who has the GPU", &e, "no GPU users listed, the cause in gpu_users_error");
                    (vec![], Some(e.to_string()))
                }
            }
        } else {
            (vec![], None)
        };
        gpu_users::mark_jobs(&mut st.jobs, &gpu_users);
        for j in st.jobs.iter_mut() {
            match warn_note(j, now) {
                Some(n) => j.set("stall_note", n),
                None => {
                    j.remove("stalled"); // a stale or leftover mark is not shown
                }
            }
            match crate::cli::out::idle_note(j, now) {
                Some(n) => j.set("idle_note", n),
                None => {
                    j.remove("idle_note");
                }
            }
            // fallback: a job with no session name shows null
            let by = j.get("by").cloned().unwrap_or(Value::Null); // no session list yet: the name typed at submit time
            j.set("by_now", by);
            if JobState::ended_nonzero(j.state()) || j.state() == "lost" {
                if let Some(log) = j.str("log").filter(|l| !l.is_empty()).map(String::from) {
                    if self.fail_lines.len() > 500 {
                        self.fail_lines.clear();
                    }
                    let line = self.fail_lines.entry(j.id().to_string()).or_insert_with(|| last_log_line(&log)).clone();
                    j.set("fail_line", line);
                }
            }
        }
        // the runs a chain reaches: a failed one's last line, as for the listed jobs
        for j in st.refs.iter_mut() {
            let by = j.get("by").cloned().unwrap_or(Value::Null); // fallback: a job with no session name shows null
            j.set("by_now", by);
            j.set("project_label", json!(agents.places.project_label(j.str("project"))));
            if JobState::ended_nonzero(j.state()) || j.state() == "lost" {
                if let Some(log) = j.str("log").filter(|l| !l.is_empty()).map(String::from) {
                    j.set("fail_line", last_log_line(&log));
                }
            }
        }
        // the agents: one scan per sample (it reads the registries every 2 s and otherwise answers from its last result)
        let jvals: Vec<Value> = st.jobs.iter().map(crate::cli::status::record_value).collect();
        let (ags, collisions) = agents.scan(&jvals, now);
        let id_name: Vec<(String, String)> = ags.iter().filter_map(|a| Some((a.get("id")?.as_str().filter(|s| !s.is_empty())?.to_string(), a.get("name")?.as_str().filter(|s| !s.is_empty())?.to_string()))).collect(); // fallback: Python does the same: an agent with no id or name is not an owner
        let seen = agents.by_seen();
        for (j, jv) in st.jobs.iter_mut().zip(&jvals) {
            j.set("by_now", job_owner_now(jv, &id_name, &seen)); // the session's name now, not the --by text typed when the job was submitted
            let label = agents.places.project_label(j.str("project")); // the label the session cards carry: the page names a project by it
            j.set("project_label", json!(label));
        }
        // fallback: a job with no name is shown by its ID, as Python
        let names: HashMap<String, String> = st.jobs.iter().chain(&st.refs).map(|j| (j.id().to_string(), j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id()).to_string())).collect();
        for j in st.jobs.iter_mut().filter(|j| j.state() == "held") {
            let chips = held_chips(j, &|d| names.get(d).cloned());
            j.set("chips", chips);
            // a plain-English warning when the job's --disk would leave too little space
            let warn = match disk_problem(j, &disks, ctx.cfg.disk_floor) {
                Some(w) => Value::from(w),
                None => Value::Null,
            };
            j.set("disk_warn", warn);
        }
        let mut v = match to_json(&st) {
            Value::Object(m) => m,
            _ => unreachable!("to_json builds an object"),
        };
        // memory pressure readings of the machine block
        let (jobs_mem, jobs_cap) = match &self.mem {
            Some((at, held, cap)) if now - at < MEM_TTL_S => (held.clone(), *cap),
            _ => {
                let be = ctx.be()?;
                let (held, cap) = match (be.jobs_held(), be.jobs_cap()) {
                    (Ok(held), Ok(cap)) => (json!(held), cap),
                    (Err(e), _) | (_, Err(e)) => {
                        fallback::used_once("jobs cap", "jobs memory cap", e, "the configured cap and no jobs memory reading");
                        (Value::Null, ctx.cfg.mem_cap()?)
                    }
                };
                self.mem = Some((now, held.clone(), cap));
                (held, cap)
            }
        };
        let m = v.get_mut("machine").and_then(Value::as_object_mut).expect("to_json has a machine block");
        m.insert("jobs_mem".into(), jobs_mem);
        m.insert("jobs_cap".into(), json!(jobs_cap));
        m.insert("psi_full".into(), psi_full()?);
        let mut block = self.storage.disks_block(&disks)?;
        let warned = self.storage.disk_warnings(&disks, now)?;
        if !warned.is_empty() {
            block["warned"] = json!(warned);
        }
        m.insert("disks".into(), block);
        v.insert("gpu_users".into(), Value::Array(gpu_users.iter().map(GpuUser::to_json).collect()));
        if let Some(e) = gpu_users_error {
            v.insert("gpu_users_error".into(), json!(e)); // not in Python's status: present only while `nvidia-smi` fails
        }
        let by = owner_breakdown(&st, &gpu_users);
        let g = &st.machine.gpu;
        let mut h = Map::new();
        h.insert("t".into(), json!(round_to(now, 2)));
        h.insert("cpu".into(), json!(st.machine.cpu_busy));
        h.insert("load".into(), json!(st.machine.load[0]));
        h.insert("mem".into(), json!(st.machine.mem_total - st.machine.mem_avail));
        // fallback: no GPU reading shows null, as Python
        h.insert("gpu".into(), g.as_ref().map(|g| json!(g.util)).unwrap_or(Value::Null));
        // fallback: no GPU reading shows null, as Python
        h.insert("vram".into(), g.as_ref().map(|g| json!(g.mem_used)).unwrap_or(Value::Null));
        // fallback: no GPU reading shows null, as Python
        h.insert("gtemp".into(), g.as_ref().and_then(|g| g.temp).map(|t| json!(t)).unwrap_or(Value::Null));
        h.extend(by);
        self.hist.push_back(Value::Object(h));
        while self.hist.len() > HISTORY_KEEP {
            self.hist.pop_front();
        }
        // fallback: a history point with no time falls outside the window
        v.insert("history".into(), Value::Array(self.hist.iter().filter(|h| h["t"].as_f64().unwrap_or(0.0) > now - 120.0).cloned().collect()));
        v.insert("headline".into(), headline(&st.jobs, &ags, now));
        let disk = disk_getter(ctx);
        let by_id: std::collections::HashMap<&str, &JobRecord> = st.jobs.iter().map(|j| (j.id(), j)).collect();
        let get = |id: &str| by_id.get(id).map(|j| (*j).clone()).or_else(|| disk(id));
        let load = Load { cpu_busy: st.machine.cpu_busy, gpu_util: g.as_ref().map(|g| g.util as f64), gpu_unreadable: st.machine.gpu_error.is_some() };
        let decision = self.idle.step(now, &auto_held_get(ctx)?, &st.jobs, &load, &get);
        v.insert("auto_held".into(), decision.block.clone());
        // the jobs, now with by_now and the stall note
        v.insert("jobs".into(), Value::Array(st.jobs.iter().map(crate::cli::status::record_value).collect()));
        v.insert("agents".into(), Value::Array(ags));
        v.insert("agent_collisions".into(), Value::Array(collisions));
        v.insert("agents_perf".into(), agents.perf_stats());
        let repl = agents.replaced_map();
        if !repl.is_empty() {
            // old session id -> the id that replaced it (/clear): correspondence.md markers still name the old one
            v.insert("replaced".into(), Value::Object(repl.into_iter().map(|(k, x)| (k, Value::String(x))).collect()));
        }
        if let Some(last) = self.analytics.stale(&ctx.cfg, now) {
            v.insert("analytics_history".into(), json!({"written": last.0})); // present only while the file is old
        }
        if let Some(vpn) = &self.vpn {
            v.insert("vpn".into(), vpn.status(now)); // not in Python's status: present only with `[vpn]` in the config
        }
        Ok(Sample { v, t: now, rates: std::mem::take(&mut st.rates), decision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::status::{Gpu, Machine, ProjectRow};

    fn st(cpu_busy: f64, projects: Vec<ProjectRow>, gpu: Option<Gpu>) -> Status {
        Status {
            t: 1000.0,
            machine: Machine { ncpu: 10, load: [0.0; 3], cpu_busy, mem_total: 100 << 20, mem_avail: 40 << 20, swap_used: 0, swap_free: 0, swap_total: 0, gpu, gpu_stale_s: None, gpu_error: None },
            jobs: vec![],
            refs: vec![],
            gpu_queue: vec![],
            projects,
            unmanaged: vec![],
            bad_records: 0,
            bad_files: vec![],
            rates: Default::default(),
        }
    }

    fn row(p: &str, cpu: i64, mem: u64) -> ProjectRow {
        ProjectRow { project: p.into(), jobs: 1, queued: 0, paused: 0, cpu_now: cpu, mem, unmanaged_cpu: 0 }
    }

    #[test]
    fn owners_split_the_load_and_leave_out_the_small() {
        // 10 cores at 50 % busy = 5.0 cores; alpha uses 3.0, beta 0.05 (under 1 % of 10 cores = 0.1: left out); the rest is outside
        let by = owner_breakdown(&st(50.0, vec![row("alpha", 300, 30 << 20), row("beta", 5, 1 << 20)], None), &[]);
        assert_eq!(by["cpu_by"], json!({"alpha": 3.0, "(outside)": 1.95}));
        // memory: total 100 MiB, used 60 MiB; alpha 30 MiB, beta 1 MiB (1 % of the whole: kept), outside 29 MiB
        assert_eq!(by["mem_by"], json!({"alpha": 30 << 20, "(outside)": 29 << 20, "beta": 1 << 20}));
        assert!(!by.contains_key("gpu_by"));
    }

    #[test]
    fn gpu_use_is_split_equally_between_the_owners_of_the_gpu() {
        let g = || Gpu { name: "x".into(), util: 40, mem_used: 0, mem_total: 1, temp: None, fan: None, power: None, power_limit: None, throttle: vec![] };
        // nobody listed: one owner, `(outside)`
        let by = owner_breakdown(&st(0.0, vec![], Some(g())), &[]);
        assert_eq!(by["gpu_by"], json!({"(outside)": 40.0}));
        assert_eq!(by["cpu_by"], json!({}));
        let u = |pid, job: Option<&str>, project: &str| GpuUser { pid, job: job.map(String::from), project: project.into(), name: "n".into() };
        // two jobs of project alpha and an outside process: owners {alpha, (outside)} take 20 each; the project is the owner, not the job
        let users = [u(1, Some("a"), "alpha"), u(2, Some("b"), "alpha"), u(3, None, "(other)")];
        assert_eq!(owner_breakdown(&st(0.0, vec![], Some(g())), &users)["gpu_by"], json!({"(outside)": 20.0, "alpha": 20.0}));
        // 40 % over three owners = 13.33, rounded to one place; an owner under 1 % of 100 would be dropped
        let users = [u(1, Some("a"), "alpha"), u(2, Some("b"), "beta"), u(3, None, "(other)")];
        assert_eq!(owner_breakdown(&st(0.0, vec![], Some(g())), &users)["gpu_by"], json!({"(outside)": 13.3, "alpha": 13.3, "beta": 13.3}));
    }
}
