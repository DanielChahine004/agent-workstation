//! The agents parts of the status answer (job.py `agents_ver`, `open_questions`, `agent_title`, `job_owner_now`, `make_headline`).

use super::owners::{by_owner, learned_owner};
use super::transcript::Ord;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

/// The agent's name for a notification; a bare session-id prefix is replaced by its project.
pub fn agent_title(a: &Value) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let n = a.get("name").and_then(Value::as_str).unwrap_or(""); // fallback: Python does the same: no name reads as empty
    if !n.is_empty() && !R.get_or_init(|| Regex::new(r"^[0-9a-f]{8}$").expect("fixed pattern")).is_match(n) {
        return n.to_string();
    }
    a.get("project_label").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("An agent").to_string() // fallback: an agent with no project label is shown as `An agent`, as Python
}

/// Every AskUserQuestion prompt open in the agents' sessions, oldest first (the status block `questions`).
pub fn open_questions(agents: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    for a in agents {
        for k in a.get("asks").and_then(Value::as_array).into_iter().flatten() { // fallback: a session with no asks list has no open questions
            out.push(json!({"id": k["id"], "session": a["id"], "agent": agent_title(a), "open_url": a.get("open_url").cloned().unwrap_or(Value::Null), "t": k["t"], "questions": k["questions"]})); // fallback: Python does the same: an agent with no link shows null
        }
    }
    out.sort_by(|a, b| a["t"].as_f64().unwrap_or(0.0).total_cmp(&b["t"].as_f64().unwrap_or(0.0))); // fallback: a question always has a time
    out
}

/// The JSON of `v` with every object's keys sorted, as `json.dumps(v, sort_keys=True)` would order them.
pub fn sorted_json(v: &Value) -> String {
    fn sort(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), sort(&m[k]))).collect::<Map<_, _>>())
            }
            Value::Array(a) => Value::Array(a.iter().map(sort).collect()),
            x => x.clone(),
        }
    }
    sort(v).to_string()
}

/// Version of the agent list without `status_since`, which grows every second (the page recomputes it from `status_t`).
pub fn agents_ver(agents: &[Value]) -> String {
    let stripped: Vec<Value> = agents
        .iter()
        .map(|a| match a {
            Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| *k != "status_since").map(|(k, v)| (k.clone(), v.clone())).collect()),
            x => x.clone(),
        })
        .collect();
    crate::web::assets::sha1_hex(&[sorted_json(&Value::Array(stripped)).as_bytes()])[..12].to_string()
}

/// The current name of the session a job belongs to: by its session id, else the session its `--by` is a form of, else the session that
/// waited on such jobs, else the stored `--by`. `id_name`: `{session id: name}`.
pub fn job_owner_now(j: &Value, id_name: &[(String, String)], seen: &Ord<Ord<Vec<String>>>) -> Value {
    if let Some(n) = j.get("session").and_then(Value::as_str).and_then(|s| id_name.iter().find(|(i, _)| i == s)) {
        return json!(n.1);
    }
    let by = j.get("by").cloned().unwrap_or(Value::Null); // fallback: Python does the same: a job with no --by shows null
    let names: HashSet<String> = id_name.iter().map(|x| x.1.clone()).collect();
    let Some(b) = by.as_str().filter(|b| !b.is_empty() && !names.contains(*b)) else { return by };
    if let Some(n) = by_owner(b, &names) {
        return json!(n);
    }
    let sids: Vec<String> = id_name.iter().map(|x| x.0.clone()).collect();
    match learned_owner(seen, b, &sids).and_then(|s| id_name.iter().find(|(i, _)| *i == s)) {
        Some((_, n)) => json!(n),
        None => by,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_questions() {
        assert_eq!(agent_title(&json!({"name": "Alpha session"})), "Alpha session");
        assert_eq!(agent_title(&json!({"name": "0a1b2c3d", "project_label": "Alpha"})), "Alpha");
        assert_eq!(agent_title(&json!({"name": ""})), "An agent");
        let a = vec![
            json!({"id": "s2", "name": "B", "open_url": null, "asks": [{"id": "k2", "t": 20.0, "questions": [{"question": "q2"}]}]}),
            json!({"id": "s1", "name": "A", "open_url": "https://claude.ai/code/x", "asks": [{"id": "k1", "t": 10.0, "questions": []}]}),
        ];
        let q = open_questions(&a);
        assert_eq!(q.iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), ["k1", "k2"]);
        assert_eq!(q[0]["agent"], "A");
    }

    #[test]
    fn the_agents_version_ignores_status_since() {
        let a = vec![json!({"id": "s", "status_since": 5, "x": 1})];
        let b = vec![json!({"x": 1, "status_since": 99, "id": "s"})];
        assert_eq!(agents_ver(&a), agents_ver(&b));
        assert_ne!(agents_ver(&a), agents_ver(&[json!({"id": "s", "x": 2})]));
        assert_eq!(agents_ver(&a).len(), 12);
    }

    #[test]
    fn job_owner_follows_session_then_shortened_name() {
        let id_name = vec![("s1".to_string(), "Analytical widget-fitting".to_string())];
        let seen = Ord::default();
        assert_eq!(job_owner_now(&json!({"session": "s1", "by": "x"}), &id_name, &seen), "Analytical widget-fitting");
        assert_eq!(job_owner_now(&json!({"by": "Analytical widget-fit"}), &id_name, &seen), "Analytical widget-fitting");
        assert_eq!(job_owner_now(&json!({"by": "someone else"}), &id_name, &seen), "someone else");
        assert_eq!(job_owner_now(&json!({}), &id_name, &seen), Value::Null);
    }
}
