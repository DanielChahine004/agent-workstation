//! Words for people: job names and project names as the page shows them (job.py `nice_job`, `project_label`), and the glance
//! line `headline` (`make_headline`).

use crate::core::record::{lane_of, Lane};
use crate::core::record::JobRecord;
use crate::core::units::fmt_bytes;
use crate::run::reason::{clip, splitlines, tail_text};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

/// A job name for people: no script extension, no underscores (`sobp_g4.py eval` -> `sobp g4 eval`); `job` if nothing is left.
pub fn nice_job(name: Option<&str>) -> String {
    static EXT: OnceLock<Regex> = OnceLock::new();
    static SEP: OnceLock<Regex> = OnceLock::new();
    // fallback: no name means an empty label
    let s = re(&EXT, r"\.(py|sh|jl|R|m|js|ipynb)\b").replace_all(name.unwrap_or(""), "");
    let s = re(&SEP, r"[\s_\-]+").replace_all(&s, " ");
    let s = s.trim();
    if s.is_empty() {
        "job".into()
    } else {
        s.into()
    }
}

const ACRONYMS: [&str; 20] = [
    "pet", "gpu", "cpu", "rf", "mri", "ct", "dna", "rna", "api", "ui", "ml", "ai", "pdf", "cli", "mcp", "css", "html", "sql", "qa", "vm",
];

static TABLE: std::sync::RwLock<Vec<(String, String)>> = std::sync::RwLock::new(Vec::new());

/// Registers the hand-written labels of the config (`[project_labels]`): job.py `PROJECT_LABELS`, which names this PC's projects, is
/// configuration here, not code. Called once by `App::new`.
pub fn set_project_labels(t: &[(String, String)]) {
    *TABLE.write().expect("label table lock") = t.to_vec();
}

type MainProject = Arc<dyn Fn(&str) -> String + Send + Sync>;

static MAIN: std::sync::RwLock<Option<MainProject>> = std::sync::RwLock::new(None);

/// Registers the worktree-to-main-project mapping (job.py `main_project`, which `project_label` applies first: a worktree shows under
/// its main project). Called once by `App::new`.
pub fn set_main_project(f: MainProject) {
    *MAIN.write().expect("main project lock") = Some(f);
}

/// The configured label of a project: matched on the full name, then on its last path part.
pub fn known_label(full: &str, last: &str) -> Option<String> {
    known_in(&TABLE.read().expect("label table lock"), full, last)
}

fn known_in(t: &[(String, String)], full: &str, last: &str) -> Option<String> {
    t.iter().find(|(k, _)| k == full).or_else(|| t.iter().find(|(k, _)| k == last)).map(|(_, v)| v.clone())
}

/// `alpha_beta_gamma` -> `Alpha beta gamma`: a configured label first; else separators become spaces, sentence case; all-caps 2-4 letter
/// words, known acronyms and letter+digit codes stay upper case. A Git worktree shows under its main project (`alpha_mem` as
/// `alpha_main`), as job.py `project_label` does. Panics when `App::new` has not registered the mapping.
pub fn project_label(name: Option<&str>) -> Option<String> {
    let name = name?.trim();
    if name.is_empty() {
        return None;
    }
    let n = name.replace('\\', "/");
    let main = match MAIN.read().expect("main project lock").as_ref() {
        Some(f) => f(n.trim_end_matches('/')),
        // the unit tests of this crate build no App: there a name is its own main project (an integration test or the server always has one)
        #[cfg(test)]
        None => n.trim_end_matches('/').to_string(),
        #[cfg(not(test))]
        None => panic!("the main-project mapping is registered by App::new, which has not run"),
    };
    label_of_main(Some(&main))
}

/// [`project_label`] for a name that is already a main project's: no worktree mapping.
pub fn label_of_main(name: Option<&str>) -> Option<String> {
    label_in(&TABLE.read().expect("label table lock"), name)
}

fn label_in(table: &[(String, String)], name: Option<&str>) -> Option<String> {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    static CAPS: OnceLock<Regex> = OnceLock::new();
    static CODE: OnceLock<Regex> = OnceLock::new();
    let name = name?.trim();
    if name.is_empty() {
        return None;
    }
    let n = name.replace('\\', "/");
    // fallback: a split always yields a first piece; the default is never used
    let last = n.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if let Some(l) = known_in(table, n.trim_end_matches('/'), last) {
        return Some(l);
    }
    let mut out: Vec<String> = re(&SPLIT, r"[_\-\s.]+")
        .split(last)
        .filter(|t| !t.is_empty())
        .map(|t| {
            let lower = t.to_lowercase();
            if re(&CAPS, r"^[A-Z]{2,4}$").is_match(t) || ACRONYMS.contains(&lower.as_str()) || re(&CODE, r"^[A-Za-z]{1,2}[0-9]+$").is_match(t) {
                t.to_uppercase()
            } else if t.chars().any(char::is_lowercase) && !t.chars().any(char::is_uppercase) {
                lower
            } else {
                t.to_string()
            }
        })
        .collect();
    let first = out.first()?;
    if *first == first.to_lowercase() {
        let mut c = first.chars();
        // fallback: an empty name has no first letter to capitalise
        let cap: String = c.next().map(|h| h.to_uppercase().collect::<String>()).unwrap_or_default() + c.as_str();
        out[0] = cap;
    }
    Some(out.join(" "))
}

/// The line of a job's log that says why it ended: the last one that looks like an error, else the last real line (progress
/// bars, blank lines and the manager's own `###` notes skipped), cut to 140 characters (job.py `last_log_line`).
pub fn last_log_line(path: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    static ERR: OnceLock<Regex> = OnceLock::new();
    let text = tail_text(std::path::Path::new(path), 80);
    let mut lines: Vec<String> = vec![];
    for raw in splitlines(&text).into_iter().rev() {
        let stripped = re(&ANSI, r"\x1b\[[0-9;?]*[A-Za-z]").replace_all(raw, "").into_owned();
        // fallback: a split always yields a first piece; the default is never used
        let ln = stripped.rsplit('\r').next().unwrap_or("").trim().to_string();
        let noise = ln.is_empty()
            || ["###", "PROGRESS", "Traceback (most recent", "File \"", "During handling"].iter().any(|p| ln.starts_with(p))
            || ln.contains("%|")
            || ln.chars().all(|c| !c.is_alphanumeric());
        if !noise {
            lines.push(ln);
        }
    }
    let err = re(&ERR, r"(?i)\b(error|exception|failed|failure|killed|fatal|abort|segmentation|out of memory|oom)\b");
    // fallback: a log with no lines gives an empty line, as Python
    let hit = lines.iter().find(|l| err.is_match(l)).or(lines.first()).cloned().unwrap_or_default();
    clip(&hit, 140)
}

/// What a held job will ask for when it starts, as short labels for its card. `names`: the name a dependency goes by.
pub fn held_chips(j: &JobRecord, name_of: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let truthy = |k: &str| j.get(k).is_some_and(|v| !v.is_null() && v != &json!(false) && v != &json!(0) && v != &json!(""));
    let mut chips = vec![];
    if truthy("gpu") {
        chips.push("GPU".to_string());
    }
    if truthy("threads") {
        // fallback: a job with no thread count shows an empty chip, as Python
        chips.push(format!("{} threads", j.get("threads").map(|t| t.to_string()).unwrap_or_default()));
    }
    if truthy("disk") {
        chips.push(format!("disk {}", fmt_bytes(j.f64("disk"))));
    }
    // fallback: a job with no dependencies has none
    for d in j.after().unwrap_or_default() {
        // fallback: a dependency not in the list shows by its ID, as Python
        chips.push(format!("after {}", name_of(&d).unwrap_or(d)));
    }
    chips
}

/// The glance line: agents needing you or working, the longest-running job that reports progress, and failures in the last hour.
pub fn headline(jobs: &[JobRecord], agents: &[Value], now: f64) -> Value {
    let truthy = |a: &Value, k: &str| crate::agents::text::truthy(a.get(k));
    let needs = agents.iter().filter(|a| truthy(a, "needs_you") || a["status"] == "waiting").count();
    let working = agents.iter().filter(|a| a["status"] == "busy" && !truthy(a, "needs_you")).count();
    let mut big: Option<&JobRecord> = None;
    for j in jobs {
        // fallback: a job with no elapsed time loses the comparison, as Python
        if lane_of(j.state()) == Some(Lane::Running) && j.get("progress").is_some_and(|p| !p.is_null()) && big.is_none_or(|b| j.f64("elapsed").unwrap_or(0.0) > b.f64("elapsed").unwrap_or(0.0)) {
            big = Some(j);
        }
    }
    let big_job = big.map(|j| {
        let pr = j.get("progress").expect("checked");
        // fallback: a progress record with no fraction shows 0 %
        json!({"name": nice_job(j.str("name")), "pct": (pr["frac"].as_f64().unwrap_or(0.0) * 100.0).round_ties_even() as i64,
               // fallback: a progress record with no ETA shows null
               "eta_s": pr.get("left").cloned().unwrap_or(Value::Null), "project": project_label(j.str("project"))})
    });
    json!({
        "needs_you": needs, "working": working,
        "jobs_running": jobs.iter().filter(|j| lane_of(j.state()) == Some(Lane::Running)).count(),
        "big_job": big_job,
        // fallback: a job that never ended is not counted as failed in the hour
        "failed_1h": jobs.iter().filter(|j| matches!(j.str("fail_kind"), Some("broke" | "setup")) && now - j.f64("ended").unwrap_or(0.0) < 3600.0).count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nice_job_cases() {
        // expected values from running job.py's nice_job and project_label (commit 36e2476)
        for (i, want) in [("sobp_g4.py eval", "sobp g4 eval"), ("make-all.sh", "make all"), ("", "job"), ("train.ipynb", "train"), ("a.pyc", "a.pyc"), ("x.m_y", "x.m y")] {
            assert_eq!(nice_job(Some(i)), want, "{i}");
        }
        assert_eq!(nice_job(None), "job");
    }

    #[test]
    fn a_configured_label_wins_on_the_full_name_then_on_the_last_part() {
        // job.py `project_label`: `n in PROJECT_LABELS or last in PROJECT_LABELS`, the full name first
        let t: Vec<(String, String)> = [("cfg_last", "By last part"), ("opt/cfg_full", "By full name"), ("cfg_full", "By last")].map(|(a, b)| (a.into(), b.into())).to_vec();
        assert_eq!(label_in(&t, Some("cfg_last")).as_deref(), Some("By last part"));
        assert_eq!(label_in(&t, Some("sub/cfg_last/")).as_deref(), Some("By last part"));
        assert_eq!(label_in(&t, Some("opt/cfg_full")).as_deref(), Some("By full name"));
        assert_eq!(label_in(&t, Some("other/cfg_full")).as_deref(), Some("By last"));
        assert_eq!(label_in(&[], Some("cfg_last")).as_deref(), Some("Cfg last"));
    }

    #[test]
    fn project_label_cases() {
        for (i, want) in [
            ("paper-explainer-videos", "Paper explainer videos"),
            ("my_gpu_tool", "My GPU tool"),
            ("run-GPU-x2", "Run GPU X2"),
            ("ABCDE_fg", "ABCDE fg"),
            ("widget_audit.v2", "Widget audit V2"),
            ("/a/b/", "B"),
            ("Mixed_Case-word", "Mixed Case word"),
            ("alpha", "Alpha"),
            ("RaDOS", "RaDOS"),
            ("opt/geant4", "Geant4"),
            ("x", "X"),
        ] {
            assert_eq!(project_label(Some(i)).as_deref(), Some(want), "{i}");
        }
        assert_eq!(project_label(Some("")), None);
        assert_eq!(project_label(None), None);
    }

    #[test]
    fn fail_line_prefers_an_error_and_skips_noise() {
        let d = crate::core::testutil::scratch("failline");
        let p = d.join("a.log");
        let w = |t: &str| std::fs::write(&p, t).unwrap();
        // expected values from running job.py's last_log_line (commit 36e2476) on the same texts
        w("start\nRuntimeError: boom\ntrailing note\n### 2026 failed (exit 1)\nPROGRESS 3/4\n 50%|#####| 1/2\n\n---\n");
        assert_eq!(last_log_line(p.to_str().unwrap()), "trailing note"); // `RuntimeError` is not the word `error`
        w("start\nerror: boom\ntrailing note\n### x\n");
        assert_eq!(last_log_line(p.to_str().unwrap()), "error: boom");
        w("a\rb\n");
        assert_eq!(last_log_line(p.to_str().unwrap()), "b");
        w("one\ntwo\n\x1b[31mthree\x1b[0m\n");
        assert_eq!(last_log_line(p.to_str().unwrap()), "three");
        w("");
        assert_eq!(last_log_line(p.to_str().unwrap()), "");
        assert_eq!(last_log_line(d.join("none.log").to_str().unwrap()), "");
        w(&format!("{}\n", "x".repeat(300)));
        assert_eq!(last_log_line(p.to_str().unwrap()).chars().count(), 140);
    }

    #[test]
    fn chips_list_what_a_held_job_asks_for() {
        let j = JobRecord::parse(r#"{"id":"h","state":"held","gpu":true,"threads":2,"disk":2147483648,"after":["a","b"]}"#).unwrap();
        let names = |d: &str| (d == "a").then(|| "fit a".to_string());
        assert_eq!(held_chips(&j, &names), ["GPU", "2 threads", "disk 2.0G", "after fit a", "after b"]);
        let j = JobRecord::parse(r#"{"id":"h","state":"held","gpu":false,"threads":0}"#).unwrap();
        assert!(held_chips(&j, &names).is_empty());
    }

    #[test]
    fn a_link_lost_job_counts_as_running() {
        let j = |s: &str| JobRecord::parse(s).unwrap();
        let jobs = [j(r#"{"id":"a","state":"link-lost"}"#), j(r#"{"id":"b","state":"running"}"#)];
        assert_eq!(headline(&jobs, &[], 0.0)["jobs_running"], 2);
    }

    #[test]
    fn headline_counts() {
        let j = |s: &str| JobRecord::parse(s).unwrap();
        let jobs = [
            j(r#"{"id":"a","state":"running","name":"fit_a.py","project":"alpha","elapsed":50,"progress":{"frac":0.456,"left":120}}"#),
            j(r#"{"id":"b","state":"running","name":"fit_b.py","project":"alpha","elapsed":90,"progress":{"frac":0.5,"left":null}}"#),
            j(r#"{"id":"c","state":"failed","fail_kind":"broke","ended":1000}"#),
            j(r#"{"id":"d","state":"failed","fail_kind":"check","ended":1000}"#),
            j(r#"{"id":"e","state":"badsetup","fail_kind":"setup","ended":1000}"#),
        ];
        let h = headline(&jobs, &[], 2000.0);
        assert_eq!((h["needs_you"].as_i64(), h["working"].as_i64()), (Some(0), Some(0)));
        let ag = [json!({"status": "busy"}), json!({"status": "busy", "needs_you": true}), json!({"status": "waiting"}), json!({"status": "idle"})];
        let h2 = headline(&jobs, &ag, 2000.0);
        assert_eq!((h2["needs_you"].as_i64(), h2["working"].as_i64()), (Some(2), Some(1))); // a waiting agent and one that needs you; one working
        assert_eq!(h["jobs_running"], 2);
        assert_eq!(h["failed_1h"], 2); // a fault and a broken setup; a check's no is not counted
        assert_eq!(h["big_job"], json!({"name": "fit b", "pct": 50, "eta_s": null, "project": "Alpha"}));
        assert_eq!(headline(&jobs, &[], 9000.0)["failed_1h"], 0);
    }
}
