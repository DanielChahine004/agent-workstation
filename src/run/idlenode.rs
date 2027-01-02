//! A cluster machine that is idle while a job waits on this PC: `job run` names it, so the run can be redone with `--on`
//! (2 Jan 2027: 30 jobs waited for this PC's memory while a configured machine of 96 threads sat at load 1.2).
//!
//! The reading is `<state>/cluster_nodes.json`, written by the dashboard's cluster sampler (not part of this repo) and only
//! read here. The sampler runs while the Map is open, so the reading is often stale; a stale one names no machine.

use super::memlog::Bytes;
use super::on::{self, Machine, Mib};
use super::oom::gb;
use crate::core::state::State;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

/// Seconds since 1970.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnixSecs(pub f64);

/// Busy threads: a load average.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Load(pub f64);

/// A count of logical threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Threads(pub u32);

/// A reading older than this says nothing about now.
const FRESH_S: f64 = 600.0;
/// A machine is idle at a load of at most this share of its threads.
const IDLE_LOAD: f64 = 0.25;
/// A GPU is idle under this share of use and of memory.
const IDLE_GPU: f64 = 0.10;
/// The memory a job with no `--mem` is taken to ask of a cluster machine.
pub const UNSTATED_ASK: Bytes = Bytes(4 << 30);
/// The most machines one line names.
const OFFERED: usize = 2;

/// What the job that waits asks of a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask {
    pub mem: Bytes,
    pub gpu: bool,
    /// `--threads`, when given.
    pub threads: Option<Threads>,
}

#[derive(Debug, Deserialize)]
struct GpuReading {
    util: Option<u64>,
    used: Option<u64>,
    total: Option<u64>,
}

impl GpuReading {
    fn idle(&self) -> bool {
        let (Some(util), Some(used), Some(total)) = (self.util, self.used, self.total) else { return false };
        (util as f64) < IDLE_GPU * 100.0 && (Mib(used).0 as f64) < IDLE_GPU * Mib(total).0 as f64
    }
}

#[derive(Debug, Deserialize)]
struct NodeReading {
    ok: bool,
    load: Option<f64>,
    threads: Option<u32>,
    mem_free: Option<u64>,
    #[serde(default)]
    gpus: Vec<GpuReading>,
}

/// One sample of the cluster, by ssh alias.
#[derive(Debug, Deserialize)]
pub struct NodesReading {
    t: f64,
    nodes: BTreeMap<String, NodeReading>,
}

impl NodesReading {
    pub fn parse(text: &str) -> serde_json::Result<NodesReading> {
        serde_json::from_str(text)
    }
}

/// A machine that could take the job now.
#[derive(Debug, Clone, PartialEq)]
pub struct IdleNode {
    /// The name `--on` takes.
    pub machine: String,
    pub load: Load,
    pub threads: Threads,
    pub mem_free: Bytes,
}

impl IdleNode {
    fn free_threads(&self) -> f64 {
        f64::from(self.threads.0) - self.load.0
    }

    fn described(&self) -> String {
        format!("{} ({} threads at load {:.1}, {} free)", self.machine, self.threads.0, self.load.0, gb(self.mem_free.0))
    }
}

/// The configured machines that could take the job `ask` now, most free threads first, at most two. A reading older than ten
/// minutes offers none.
pub fn idle_nodes(reading: &NodesReading, now: UnixSecs, ask: &Ask, machines: &[Machine]) -> Vec<IdleNode> {
    if now.0 - reading.t > FRESH_S {
        return Vec::new();
    }
    let mut found: Vec<IdleNode> = machines
        .iter()
        .filter_map(|m| {
            let n = reading.nodes.get(&m.ssh).filter(|n| n.ok)?;
            let (load, threads, mem_free) = (n.load?, n.threads?, n.mem_free?);
            // `--on` refuses a CPU job on a gpu_only machine and a GPU job on a machine with no GPU rule (`on::check_asks`)
            let gpu_fits = if ask.gpu { (m.limits.gpu_only || m.limits.gpu_pick.is_some()) && n.gpus.iter().any(GpuReading::idle) } else { !m.limits.gpu_only };
            let threads_fit = ask.threads.zip(m.limits.max_threads).is_none_or(|(t, max)| t.0 <= max);
            // fallback: a machine with no min_free_gb limit keeps no margin
            let margin = m.limits.min_free_gb.map_or(0, |g| (g * (1u64 << 30) as f64) as u64);
            let fits = gpu_fits && threads_fit && load <= IDLE_LOAD * f64::from(threads) && mem_free >= ask.mem.0.saturating_add(margin);
            fits.then(|| IdleNode { machine: m.name.clone(), load: Load(load), threads: Threads(threads), mem_free: Bytes(mem_free) })
        })
        .collect();
    found.sort_by(|a, b| b.free_threads().total_cmp(&a.free_threads()));
    found.truncate(OFFERED);
    found
}

/// [`idle_nodes`] of the state folder's reading and the machines file. Without a machines file there is no cluster; a broken
/// one is a named fallback.
pub fn idle_now(state: &State, machines_file: &Path, never_on: &[String], now: UnixSecs, ask: &Ask) -> Vec<IdleNode> {
    if !machines_file.exists() {
        return Vec::new();
    }
    // fallback: an absent or unreadable sample is no reading, so no machine is named
    let Ok(text) = std::fs::read_to_string(state.dir().join("cluster_nodes.json")) else { return Vec::new() };
    // fallback: a damaged sample is no reading, so no machine is named
    let Ok(reading) = NodesReading::parse(&text) else { return Vec::new() };
    match on::load_machines(machines_file, never_on) {
        Ok(machines) => idle_nodes(&reading, now, ask, &machines),
        Err(e) => {
            crate::core::fallback::used("cluster machine for a waiting job", e, "no machine named");
            Vec::new()
        }
    }
}

/// What on this PC the job waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitsFor {
    Memory,
    Gpu,
}

/// Say on stderr that `nodes` are idle while job `id` waits here, and count it in `<state>/cluster_hint.jsonl`. No nodes:
/// nothing is said.
pub fn say(state: &State, id: &str, waits: WaitsFor, now: UnixSecs, nodes: &[IdleNode]) {
    let Some(first) = nodes.first() else { return };
    let what = match waits {
        WaitsFor::Memory => "memory",
        WaitsFor::Gpu => "the GPU",
    };
    let named: Vec<String> = nodes.iter().map(IdleNode::described).collect();
    let are = if nodes.len() == 1 { "is" } else { "are" };
    eprintln!("job run: this job waits for {what} here; {} {are} idle now: `job stop {id}`, then --on {} would start it now", named.join(" and "), first.machine);
    // one line a time it is said, so how often it fires can be counted; a log that cannot be written stops no job
    let line = json!({"t": now.0, "id": id, "node": first.machine, "load": first.load.0, "free": first.mem_free.0});
    if let Err(e) = crate::core::state::append(&state.dir().join("cluster_hint.jsonl"), format!("{line}\n").as_bytes()) {
        crate::core::fallback::used("count of idle cluster machines named", e, "the line on stderr alone");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;
    const NOW: UnixSecs = UnixSecs(1_798_865_700.0);

    fn machines(extra: &str) -> Vec<Machine> {
        let d = crate::core::testutil::scratch("idlenode");
        let file = d.join("machines.toml");
        let text: String = ["node1", "node2", "node3"].iter().map(|n| format!("[{n}]\nssh = \"{n}\"\nroot = \"~/w\"\n")).collect();
        std::fs::write(&file, text + extra).unwrap();
        on::load_machines(&file, &[]).unwrap()
    }

    /// The reading of 2 Jan 2027 15:53 under made-up names: load, threads, free memory and GPU numbers as sampled.
    fn reading() -> NodesReading {
        NodesReading::parse(
            r#"{"t": 1798865626.7, "nodes": {
              "node1": {"ok": true, "load": 6.8, "threads": 96, "mem_free": 195863273472, "gpus": [{"util": 0, "used": 1, "total": 46068}]},
              "node2": {"ok": true, "load": 71.9, "threads": 96, "mem_free": 94656282624, "gpus": [{"util": 16, "used": 1741, "total": 46068}]},
              "node3": {"ok": true, "load": 0.1, "threads": 16, "mem_free": 178099781632, "gpus": []}}}"#,
        )
        .unwrap()
    }

    fn ask(gb: u64, gpu: bool) -> Ask {
        Ask { mem: Bytes(gb * G), gpu, threads: None }
    }

    fn names(found: &[IdleNode]) -> Vec<&str> {
        found.iter().map(|n| n.machine.as_str()).collect()
    }

    #[test]
    fn the_reading_of_2_jan_offers_the_two_idle_machines_and_not_the_busy_one() {
        let found = idle_nodes(&reading(), NOW, &ask(3, false), &machines(""));
        assert_eq!(names(&found), ["node1", "node3"]);
        assert_eq!((found[0].load, found[0].threads, found[0].mem_free), (Load(6.8), Threads(96), Bytes(195_863_273_472)));
    }

    #[test]
    fn a_busy_node_is_not_offered() {
        // 71.9 of 96 threads is over a quarter, though it has the most free threads of the machines listed here
        let only = &machines("")[1..2];
        assert_eq!(idle_nodes(&reading(), NOW, &ask(3, false), only), []);
    }

    #[test]
    fn a_reading_older_than_ten_minutes_offers_none() {
        let t = 1_798_865_626.7;
        assert_eq!(idle_nodes(&reading(), UnixSecs(t + 599.0), &ask(3, false), &machines("")).len(), 2);
        assert_eq!(idle_nodes(&reading(), UnixSecs(t + 601.0), &ask(3, false), &machines("")), []);
    }

    #[test]
    fn a_gpu_only_node_is_offered_only_to_a_gpu_job_with_a_gpu_idle_there() {
        let mut ms = machines("");
        ms[0].limits.gpu_only = true;
        ms[1].limits.gpu_only = true;
        assert_eq!(names(&idle_nodes(&reading(), NOW, &ask(3, false), &ms)), ["node3"]);
        // node2 is busy; node3 has no GPU
        assert_eq!(names(&idle_nodes(&reading(), NOW, &ask(3, true), &ms)), ["node1"]);
        // a GPU at 10% of its memory is taken
        let full = NodesReading::parse(r#"{"t": 1798865626.7, "nodes": {"node1": {"ok": true, "load": 1.0, "threads": 96, "mem_free": 195863273472, "gpus": [{"util": 0, "used": 4607, "total": 46068}]}}}"#).unwrap();
        assert_eq!(idle_nodes(&full, NOW, &ask(3, true), &ms), []);
    }

    #[test]
    fn a_node_without_enough_free_memory_is_not_offered() {
        // node1 has 182.4 GB free, node3 165.9 GB
        assert_eq!(names(&idle_nodes(&reading(), NOW, &ask(170, false), &machines(""))), ["node1"]);
        let mut ms = machines("");
        ms[0].limits.min_free_gb = Some(20.0);
        assert_eq!(names(&idle_nodes(&reading(), NOW, &ask(170, false), &ms)), Vec::<&str>::new());
    }

    #[test]
    fn a_node_that_is_not_ok_or_not_configured_is_not_offered() {
        let r = NodesReading::parse(r#"{"t": 1798865626.7, "nodes": {"node1": {"ok": false, "err": "timed out"}, "other": {"ok": true, "load": 0.0, "threads": 8, "mem_free": 99000000000}}}"#).unwrap();
        assert_eq!(idle_nodes(&r, NOW, &ask(3, false), &machines("")), []);
    }

    #[test]
    fn the_two_with_the_most_free_threads_are_offered() {
        let r = NodesReading::parse(
            r#"{"t": 1798865626.7, "nodes": {
              "node1": {"ok": true, "load": 0.0, "threads": 8, "mem_free": 99000000000},
              "node2": {"ok": true, "load": 0.0, "threads": 64, "mem_free": 99000000000},
              "node3": {"ok": true, "load": 0.0, "threads": 32, "mem_free": 99000000000}}}"#,
        )
        .unwrap();
        assert_eq!(names(&idle_nodes(&r, NOW, &ask(3, false), &machines(""))), ["node2", "node3"]);
    }
}
