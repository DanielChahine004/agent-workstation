//! Cluster jobs on the Map (job.py `job_node`, `node_queue_order`, 72a736d): a job whose command is `ssh <node> ...` runs on that
//! node (one of the `cluster_nodes` of the config), not on this PC, so the status tags it with `node` (and `node_place` while it waits) and the Map draws it in the node's column.

use super::text::shlex_split;
use crate::core::record::JobRecord;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// ssh options that take a value (`-o X`, `-p 22`, `-J host`, ...).
const SSH_ARG_OPTS: &str = "BbcDEeFIiJLlmOopQRSWw";

/// The cluster node a job runs on, or None: its command (or the command inside `bash -c`) starts with `ssh [options] [user@]<node>`,
/// `<node>` being one of `nodes` (the `cluster_nodes` config key; none configured means no job has a node).
pub fn job_node<'a>(cmd: &str, nodes: &'a [String]) -> Option<&'a str> {
    // fallback: a command shlex cannot split belongs to no node, as Python (`except ValueError: return None`)
    let t = shlex_split(cmd).ok()?;
    // fallback: a path with no last part has no program name, so it matches no program
    let base = |s: &str| Path::new(s).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if t.len() >= 3 && matches!(base(&t[0]).as_str(), "bash" | "sh" | "zsh") && matches!(t[1].as_str(), "-c" | "-lc" | "-ec") {
        return job_node(&t[2], nodes);
    }
    if t.is_empty() || base(&t[0]) != "ssh" {
        return None;
    }
    let mut i = 1;
    while i < t.len() {
        let a = &t[i];
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        let mut cs = a.chars();
        let takes_value = a.chars().count() == 2 && cs.nth(1).is_some_and(|c| SSH_ARG_OPTS.contains(c));
        i += if takes_value { 2 } else { 1 };
    }
    // fallback: no word after the options means no host, which names no node
    let host = t.get(i).map(|h| h.rsplit('@').next().expect("rsplit yields a piece")).unwrap_or("");
    nodes.iter().map(String::as_str).find(|n| *n == host)
}

/// `{job id: place}` for the jobs waiting on each node, place 1 = starts next. Start order: the job manager's queue time, with a job
/// after the jobs it waits for (`--after`) that are themselves still waiting. `jobs` carry `node`, `state`, `after`.
pub fn node_queue_order(jobs: &[JobRecord], nodes: &[String]) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    for node in nodes {
        let mut left: Vec<&JobRecord> = jobs.iter().filter(|j| j.str("node") == Some(node.as_str()) && matches!(j.state(), "waiting" | "queued")).collect();
        // fallback: a missing time counts as 0, as Python (`submitted or 0`)
        let sub = |j: &JobRecord| j.f64("submitted").filter(|x| *x != 0.0).unwrap_or(0.0);
        // fallback: a job with no queue time queues by its submit time, as Python
        let when = |j: &JobRecord| j.f64("queued_at").unwrap_or_else(|| sub(j));
        left.sort_by(|a, b| when(a).total_cmp(&when(b)).then(sub(a).total_cmp(&sub(b))).then_with(|| a.id().cmp(b.id())));
        let mut order: Vec<String> = Vec::new();
        while !left.is_empty() {
            let ids: HashSet<&str> = left.iter().map(|j| j.id()).collect();
            let waits_for = |j: &JobRecord| -> bool {
                match j.after() {
                    Ok(a) => a.iter().any(|d| ids.contains(d.as_str())),
                    Err(e) => {
                        // fallback: a record whose `after` cannot be read waits for nothing, as Python's `or []` does for an empty one
                        crate::core::fallback::used_once(j.id(), "after of a cluster job", e, "no dependency");
                        false
                    }
                }
            };
            // a cycle cannot occur; left[0] only guards a loop
            // fallback: if every job waits for another (a cycle, which cannot occur) the first goes, as Python
            let at = left.iter().position(|j| !waits_for(j)).unwrap_or(0);
            order.push(left.remove(at).id().to_string());
        }
        out.extend(order.into_iter().enumerate().map(|(n, id)| (id, n as u64 + 1)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// The four machines the corpus (`tests/data/live1/gen_cluster_jobs.py`) is generated for.
    fn nodes() -> Vec<String> {
        ["node1", "node2", "node3", "node4"].map(String::from).to_vec()
    }

    fn corpus() -> Value {
        serde_json::from_str(include_str!("../../tests/data/live1/cluster_jobs.json")).unwrap()
    }

    #[test]
    fn job_node_matches_pythons_answers_on_the_corpus() {
        // the corpus is Python's job_node on each command (tests/data/live1/gen_cluster_jobs.py, job.py at 72a736d)
        let c = corpus();
        let rows = c["job_node"].as_array().unwrap();
        assert_eq!(rows.len(), 43);
        for r in rows {
            let want = r[1].as_str();
            // a null command is Python's `cmd or ""`
            let nodes = nodes();
            let got = job_node(r[0].as_str().unwrap_or(""), &nodes);
            assert_eq!(got, want, "{}", r[0]);
        }
    }

    #[test]
    fn queue_order_matches_pythons_answers_on_the_corpus() {
        let c = corpus();
        let cases = c["queue_order"].as_array().unwrap();
        assert_eq!(cases.len(), 10);
        for case in cases {
            let jobs: Vec<JobRecord> = case[0].as_array().unwrap().iter().map(|j| JobRecord::from_value(j.clone()).unwrap()).collect();
            let want: HashMap<String, u64> = case[1].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap())).collect();
            assert_eq!(node_queue_order(&jobs, &nodes()), want, "{}", case[0]);
        }
    }

    #[test]
    fn no_configured_node_means_no_job_has_a_node() {
        assert_eq!(job_node("ssh node1 ls", &[]), None);
        assert!(node_queue_order(&[JobRecord::from_value(serde_json::json!({"id": "a", "node": "node1", "state": "waiting"})).unwrap()], &[]).is_empty());
    }
}
