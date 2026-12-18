//! Which session owns a job whose `--by` text is no session's name (job.py `by_owner`, `learn_owners`, `learned_owner`).

use super::transcript::Ord;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn nz(x: &str) -> String {
    x.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// The one session name that a job's `--by` is an earlier or shortened form of: they share a long common start (12+ letters and
/// digits, and most of the shorter one). None when no name, or more than one, fits.
pub fn by_owner(by: &str, names: &HashSet<String>) -> Option<String> {
    let b: Vec<char> = nz(by).chars().collect();
    let mut hits: Vec<&String> = vec![];
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    for n in sorted {
        let m: Vec<char> = nz(n).chars().collect();
        let k = b.iter().zip(m.iter()).take_while(|(x, y)| x == y).count();
        if k >= 12 && k as f64 >= 0.6 * b.len().min(m.len()) as f64 {
            hits.push(n);
        }
    }
    if hits.len() == 1 { Some(hits[0].clone()) } else { None }
}

/// Remember which session waits on the jobs started under a `--by` name that is no session's name. `seen`: `{by: {session id: [job ids]}}`,
/// updated in place; `waits`: `{session id: [job ids]}`. True when it changed.
pub fn learn_owners(seen: &mut Ord<Ord<Vec<String>>>, waits: &HashMap<String, Vec<String>>, jobs: &[Value], names: &HashSet<String>) -> bool {
    let by_id: HashMap<&str, &Value> = jobs.iter().filter_map(|j| Some((j.get("id")?.as_str()?, j))).collect();
    let mut changed = false;
    let mut sids: Vec<&String> = waits.keys().collect();
    sids.sort();
    for sid in sids {
        for i in &waits[sid] {
            let b = by_id.get(i.as_str()).and_then(|j| j.get("by")).and_then(Value::as_str).unwrap_or(""); // fallback: Python does the same: a job with no --by teaches nothing
            if b.is_empty() || b == "unknown" || b.starts_with("session-") || names.contains(b) || by_owner(b, names).is_some() {
                continue;
            }
            if !seen.contains(b) {
                seen.insert(b.to_string(), Ord::default());
            }
            let per = seen.get_mut(b).expect("just inserted");
            if !per.contains(sid) {
                per.insert(sid.clone(), vec![]);
            }
            let got = per.get_mut(sid).expect("just inserted");
            if !got.contains(i) {
                got.push(i.clone());
                let n = got.len();
                if n > 20 {
                    got.drain(..n - 20);
                }
                changed = true;
            }
        }
    }
    while seen.len() > 200 {
        seen.0.remove(0);
    }
    changed
}

/// The live session that has waited on the most jobs started under this name (the first to, on a tie), or None.
pub fn learned_owner(seen: &Ord<Ord<Vec<String>>>, by: &str, sids: &[String]) -> Option<String> {
    let per = seen.get(by)?;
    let mut best: Option<(&String, usize)> = None;
    for (s, v) in per.iter() {
        if sids.contains(s) && best.is_none_or(|b| v.len() > b.1) {
            best = Some((s, v.len()));
        }
    }
    best.map(|b| b.0.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortened_session_names_find_their_owner() {
        let names: HashSet<String> = ["Analytical widget-fitting".to_string(), "Other session".to_string()].into();
        // job.py by_owner("Analytical widget-fit", names) -> "Analytical widget-fitting"
        assert_eq!(by_owner("Analytical widget-fit", &names).as_deref(), Some("Analytical widget-fitting"));
        assert_eq!(by_owner("voxel3d", &names), None);
        let two: HashSet<String> = ["Analytical widget-fitting".to_string(), "Analytical widget-fit 2".to_string()].into();
        assert_eq!(by_owner("Analytical widget-fit", &two), None);
    }
}
