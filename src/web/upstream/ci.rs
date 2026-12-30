//! Upstream CI triage (job.py `ci_triage.py`): when a pull request of the user's on a repo the user does not own has a failing CI
//! job, classify the job's log and tell the upstream manager once. The caller passes the fetchers and the courier; nothing here
//! calls GitHub or a session by itself.
//!
//! Flow per poll: failing PR items -> failed jobs of the head sha -> jobs not yet recorded are classified (log fetched once, the class
//! kept in the state file; an aggregator job is left out) -> ONE message for all PRs with unsent jobs (at most 8 rows per PR, below
//! MSG_MAX characters; PRs that do not fit wait for the next poll) -> deliver -> record the outcome.

use super::courier::{Courier, Delivery};
use super::ghcli::GhApi;
use super::jv::{cut, get, int, pretty, s};
use crate::core::state::{write_atomic, FileLock, Mode};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const MAX_TRIES: i64 = 3;
pub const LINE_MAX: usize = 200;
pub const ROWS_MAX: usize = 8;
/// Below the nudge text limit of 4000.
pub const MSG_MAX: usize = 3500;
/// A gate job that fails because another job failed (or was cancelled); its log names no cause.
pub const AGGREGATOR: &str = "Jobs did not succeed";
pub const SIGN_OFF: &str = "No reruns: the user's account lacks the admin rights a rerun needs. Post nothing upstream without the user's yes.";
pub const CI_FAILED: [&str; 2] = ["failure", "timed_out"];

/// Ordered table: the first log line that matches any pattern decides. (class, regex, where the line was seen)
pub const PATTERNS: [(&str, &str, &str); 19] = [
    ("infrastructure", r"403\s+Forbidden", "apt fetch from packages.microsoft.com, PR 2717 job 153933726087 (celeritas)"),
    ("infrastructure", r"is no longer signed", "apt message for an expired repository key; named in the spec, not yet in a fixture"),
    ("infrastructure", r"NO_PUBKEY", "apt message for a missing repository key; named in the spec, not yet in a fixture"),
    ("infrastructure", r"E: Failed to fetch", "apt fetch failure, PR 2717 job 153933726087 (celeritas)"),
    ("infrastructure", r"==> Error: The following packages failed to install",
     "spack summary of a failed package install, PR 2744 job 153942615918 (celeritas); classified by the package named below it"),
    ("infrastructure", r"received a shutdown signal", "runner lost its machine; named in the spec, not yet in a fixture"),
    ("infrastructure", r"lost communication with the server", "runner lost its server; named in the spec, not yet in a fixture"),
    ("infrastructure", r"Could not resolve host", "network failure; named in the spec, not yet in a fixture"),
    ("infrastructure", r"Connection timed out", "network failure; named in the spec, not yet in a fixture"),
    ("infrastructure", r"ETIMEDOUT", "node network failure; named in the spec, not yet in a fixture"),
    ("infrastructure", r"API rate limit", "GitHub API limit; named in the spec, not yet in a fixture"),
    ("our code", r"\bFAILED: ", "ninja failed build step, PR 2744 job 153899866046 (celeritas)"),
    ("our code", r": error:", "gcc and clang compiler error; named in the spec, not yet in a fixture"),
    ("our code", r"\berror C\d{4}", "MSVC compiler error (C2220 'warning treated as an error'), PR 2744 job 153899866046 (celeritas)"),
    ("our code", r"\bwarning C\d{4}", "MSVC warning under warnings-as-errors (C4244), PR 2744 job 153899866046 (celeritas)"),
    ("our code", r"tests failed out of", "ctest summary; named in the spec, not yet in a fixture"),
    ("our code", r"The following tests FAILED", "ctest failure list; named in the spec, not yet in a fixture"),
    ("our code", r"^\s*- hook id: ", "pre-commit failure detail (printed only for a failing hook); named in the spec, not yet in a fixture"),
    ("our code", r"\.{3,}\s*Failed\s*$", "pre-commit hook result line, clang-format among them; named in the spec, not yet in a fixture"),
];

struct Rx {
    patterns: Vec<(&'static str, Regex)>,
    ansi: Regex,
    stamp: Regex,
    pkg: Regex,
}

fn rx() -> &'static Rx {
    static R: std::sync::OnceLock<Rx> = std::sync::OnceLock::new();
    R.get_or_init(|| Rx {
        patterns: PATTERNS.iter().map(|(c, p, _)| (*c, Regex::new(p).expect("static pattern"))).collect(),
        // GitHub logs carry colour codes as a literal "^[[1;31m" (seen in the spack fixture)
        ansi: Regex::new(r"(?:\x1b|\^\[)\[[0-9;]*m").expect("static pattern"),
        // `gh run view --log` prefix: job, step, timestamp (a byte-order mark may sit before the stamp)
        stamp: Regex::new("^[^\t]*\t[^\t]*\t\u{feff}?\\S+Z ?").expect("static pattern"),
        // spack: `name@version/hash: log path`
        pkg: Regex::new(r"^\s*([A-Za-z0-9_.+-]+)@\S+/[a-z0-9]{8,}\s*:").expect("static pattern"),
    })
}

fn clean_line(line: &str) -> String {
    let r = rx();
    r.stamp.replace(&r.ansi.replace_all(line, ""), "").trim_end().to_string()
}

/// (class, detail) of a failed job's log. Class: infrastructure, our code or unknown. detail: the matching line cut to LINE_MAX
/// characters, or the reason when unknown. `own`: the repository's own package name (a spack failure in it is our code).
pub fn classify(text: &str, own: Option<&str>) -> (String, String) {
    if text.trim().is_empty() {
        return ("unknown".into(), "log empty".into());
    }
    let r = rx();
    let lines: Vec<String> = text.lines().map(clean_line).collect();
    for (n, line) in lines.iter().enumerate() {
        for (cls, re) in &r.patterns {
            if re.is_match(line) {
                let mut cls = *cls;
                if line.starts_with("==> Error: The following packages failed") {
                    let pkgs: Vec<String> = lines.iter().skip(n + 1).take(19).filter_map(|x| r.pkg.captures(x).map(|m| m[1].to_lowercase())).collect();
                    if own.is_some_and(|o| pkgs.contains(&o.to_lowercase())) {
                        cls = "our code";
                    }
                }
                return (cls.into(), cut(line, LINE_MAX));
            }
        }
    }
    ("unknown".into(), "no pattern matched the log".into())
}

/// The class word of a PR from its jobs' classes: one class, or mixed.
pub fn summary(classes: &[String]) -> String {
    let mut cs: Vec<&String> = classes.iter().collect();
    cs.sort();
    cs.dedup();
    if cs.len() > 1 {
        "mixed".into()
    } else {
        cs[0].clone()
    }
}

/// 'CI failing: infrastructure (2 jobs)' for the push; the count only when it is above one.
pub fn push_text(classes: &[String]) -> String {
    let n = classes.len();
    let mut cs: Vec<&String> = classes.iter().collect();
    cs.sort();
    cs.dedup();
    format!("CI failing: {}{}", summary(classes), if n > 1 && cs.len() == 1 { format!(" ({n} jobs)") } else { String::new() })
}

#[derive(Debug, Clone)]
pub struct CiJob {
    /// A GitHub job id (a number) or `status:<context>`.
    pub id: Value,
    pub name: String,
    pub url: String,
    pub actions: bool,
    pub reason: Option<String>,
}

pub enum LogErr {
    /// gh could not give the log (Python `RuntimeError`).
    Unavailable(String),
    /// Anything else broke while fetching.
    Broke(String),
}

pub type FetchJobs = Box<dyn Fn(&str, &str) -> Result<Vec<CiJob>, String> + Send + Sync>;
pub type FetchLog = Box<dyn Fn(&str, &Value) -> Result<String, LogErr> + Send + Sync>;
pub type Deliver = Box<dyn Fn(&str) -> (Delivery, String) + Send + Sync>;
pub type Log = Box<dyn Fn(&str) + Send + Sync>;

pub struct CiTriage {
    path: PathBuf,
    fetch_jobs: FetchJobs,
    fetch_log: FetchLog,
    deliver: Deliver,
    log: Log,
    /// One check at a time.
    lock: Mutex<()>,
}

pub fn stderr_log() -> Log {
    Box::new(|m| eprintln!("ci_triage: {m}"))
}

impl CiTriage {
    pub fn new(path: PathBuf, fetch_jobs: FetchJobs, fetch_log: FetchLog, deliver: Deliver, log: Log) -> CiTriage {
        CiTriage { path, fetch_jobs, fetch_log, deliver, log, lock: Mutex::new(()) }
    }

    /// The real glue: `gh` through `api`, delivery to the upstream manager through `courier`.
    pub fn live(state_dir: &std::path::Path, api: Arc<dyn GhApi>, courier: Arc<dyn Courier>, owner: String) -> CiTriage {
        let a1 = Arc::clone(&api);
        let a2 = api;
        CiTriage::new(state_dir.join("ci_triage.json"), Box::new(move |repo, sha| gh_ci_jobs(&*a1, repo, sha)), Box::new(move |repo, id| gh_ci_log(&*a2, repo, id)),
            Box::new(move |text| courier.say(&owner, text, "Sent by the job manager's CI watcher (not typed by the user):", "ci")), stderr_log())
    }

    /// state file: {"jobs": {"repo#N@sha:jobid": {"cls", "line", "name", "url", "status", "tries"}}}; status: unsent, sent, sending, skip
    fn read(&self) -> Result<Map<String, Value>, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => {
                let d: Value = serde_json::from_str(&t).map_err(|e| format!("{} is not JSON: {e}", self.path.display()))?;
                match get(&d, "jobs") {
                    Value::Object(m) => Ok(m.clone()),
                    _ => Err(format!("{} has no \"jobs\" object", self.path.display())),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(format!("cannot read {}: {e}", self.path.display())),
        }
    }

    fn update<T>(&self, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Result<T, String> {
        let lock = self.path.with_file_name("ci_triage.json.lock");
        let _g = FileLock::acquire(&lock).map_err(|e| e.to_string())?;
        let mut jobs = self.read()?;
        let r = f(&mut jobs);
        write_atomic(&self.path, pretty(&json!({"jobs": jobs})).as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
        Ok(r)
    }

    /// `items`: PR items (repo, number, sha, ci, url); `me`: the user's GitHub login. Returns {"repo#N": [classes of its failed jobs,
    /// aggregators left out]} for the failing PRs on repos the user does not own. One PR's failure is logged; the next goes on.
    pub fn check(&self, items: &[Value], me: &str) -> Map<String, Value> {
        let _one = self.lock.lock().expect("triage lock");
        let mut out = Map::new();
        let mut pending: Vec<(&Value, Vec<String>)> = vec![];
        for it in items {
            let repo = s(get(it, "repo"));
            if s(get(it, "ci")) != "failing" || repo.split('/').next().expect("one piece").eq_ignore_ascii_case(me) {
                continue;
            }
            let pk = format!("{repo}#{}", super::jv::py_id(get(it, "number")));
            match self.pr(it, &pk) {
                Err(e) => (self.log)(&format!("{pk}: {e}")),
                Ok((classes, todo)) => {
                    if !classes.is_empty() {
                        out.insert(pk, json!(classes));
                    }
                    if !todo.is_empty() {
                        pending.push((it, todo));
                    }
                }
            }
        }
        if !pending.is_empty() {
            if let Err(e) = self.send(&pending) {
                (self.log)(&e);
            }
        }
        out
    }

    /// The record of one job: its log fetched and classed; any failure makes it unknown with the reason.
    fn one(&self, it: &Value, j: &CiJob) -> (String, String) {
        if !j.actions {
            return ("unknown".into(), match &j.reason {
                Some(r) if !r.is_empty() => r.clone(),
                _ => "not a GitHub Actions job: no log to fetch".into(),
            });
        }
        let repo = s(get(it, "repo"));
        match (self.fetch_log)(repo, &j.id) {
            Ok(text) => {
                if text.contains(AGGREGATOR) {
                    return ("aggregator".into(), AGGREGATOR.into());
                }
                classify(&text, repo.split('/').nth(1))
            }
            Err(LogErr::Unavailable(e)) => ("unknown".into(), format!("log not available: {e}")),
            Err(LogErr::Broke(e)) => ("unknown".into(), format!("log fetch broke: {e}")),
        }
    }

    fn pr(&self, it: &Value, pk: &str) -> Result<(Vec<String>, Vec<String>), String> {
        let sha = s(get(it, "sha"));
        if sha.is_empty() {
            return Err("the pull request item has no head sha".into());
        }
        let jobs = (self.fetch_jobs)(s(get(it, "repo")), sha)?;
        let keys: Vec<(String, &CiJob)> = jobs.iter().map(|j| (format!("{pk}@{sha}:{}", match &j.id { Value::String(t) => t.clone(), v => v.to_string() }), j)).collect();
        let known = self.read()?;
        let mut recs: Vec<(String, Value)> = vec![];
        for (k, j) in &keys {
            if !known.contains_key(k) {
                let (cls, line) = self.one(it, j);
                let status = if cls == "aggregator" { "skip" } else { "unsent" };
                recs.push((k.clone(), json!({"cls": cls, "line": line, "name": j.name, "url": j.url, "tries": 0, "status": status})));
            }
        }
        if !recs.is_empty() {
            self.update(|d| {
                for (k, v) in recs {
                    d.entry(k).or_insert(v);
                }
            })?;
        }
        let state = self.read()?;
        let mine: Vec<&String> = keys.iter().map(|(k, _)| k).filter(|k| state.get(*k).is_some_and(|r| s(get(r, "status")) != "skip")).collect();
        let todo = mine.iter().filter(|k| s(get(&state[**k], "status")) == "unsent" && int(get(&state[**k], "tries")).is_some_and(|t| t < MAX_TRIES)).map(|k| (*k).clone()).collect();
        Ok((mine.iter().map(|k| s(get(&state[*k], "cls")).to_string()).collect(), todo))
    }

    fn send(&self, pending: &[(&Value, Vec<String>)]) -> Result<(), String> {
        let state = self.read()?;
        let mut sections: Vec<String> = vec![];
        let mut sent_keys: Vec<String> = vec![];
        for (it, todo) in pending {
            let mut rows: Vec<String> = todo.iter().take(ROWS_MAX).map(|k| {
                let r = &state[k];
                format!("- {}: {}: {} ({})", s(get(r, "name")), s(get(r, "cls")), cut(s(get(r, "line")), LINE_MAX), s(get(r, "url")))
            }).collect();
            if todo.len() > ROWS_MAX {
                rows.push(format!("+{} more", todo.len() - ROWS_MAX));
            }
            let mut head = vec![format!("CI failing on {} PR {}, head {}", s(get(it, "repo")), super::jv::py_id(get(it, "number")), cut(s(get(it, "sha")), 12))];
            head.extend(rows);
            let sec = head.join("\n");
            let mut all = sections.clone();
            all.push(sec.clone());
            if all.join("\n\n").chars().count() + SIGN_OFF.chars().count() + 2 > MSG_MAX {
                if sections.is_empty() {
                    return Err("one pull request's rows exceed the message limit".into());
                }
                continue; // waits for the next poll
            }
            sections.push(sec);
            sent_keys.extend(todo.iter().cloned());
        }
        let (status, why) = (self.deliver)(&format!("{}\n\n{SIGN_OFF}", sections.join("\n\n")));
        match status {
            Delivery::Sent => self.update(|d| set_status(d, &sent_keys, "sent")),
            Delivery::Sending => {
                self.update(|d| set_status(d, &sent_keys, "sending"))?;
                (self.log)(&format!("delivery not confirmed ({why}); not resent"));
                Ok(())
            }
            Delivery::Unsent => {
                (self.log)(&format!("not delivered, will retry ({why})"));
                Ok(())
            }
            Delivery::Failed => {
                let n = self.update(|d| {
                    let mut top = 0;
                    for k in &sent_keys {
                        let t = int(get(&d[k], "tries")).expect("a record's tries is a number") + 1;
                        d[k]["tries"] = json!(t);
                        top = top.max(t);
                    }
                    top
                })?;
                (self.log)(&format!("delivery failed ({why}); try {n} of {MAX_TRIES}{}", if n >= MAX_TRIES { "; giving up on these jobs" } else { "" }));
                Ok(())
            }
        }
    }

    pub fn records(&self) -> Result<Map<String, Value>, String> {
        self.read()
    }
}

fn set_status(d: &mut Map<String, Value>, keys: &[String], status: &str) {
    for k in keys {
        d[k]["status"] = json!(status);
    }
}

// ---------------------------------------------------------------- gh glue

fn repo_ok(repo: &str) -> bool {
    match repo.split_once('/') {
        Some((a, b)) => [a, b].iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-')),
        None => false,
    }
}

/// The failed check runs of one commit, then the failing status contexts (no log): [{id, name, url, actions}].
pub fn gh_ci_jobs(api: &dyn GhApi, repo: &str, sha: &str) -> Result<Vec<CiJob>, String> {
    if !repo_ok(repo) || !(7..=40).contains(&sha.len()) || !sha.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
        return Err("refusing an unexpected repository or sha".into());
    }
    let args = |path: String, jq: &str| vec!["api".to_string(), "-X".into(), "GET".into(), path, "--jq".into(), jq.into()];
    // Python: `json.loads(out or "[]")`: only an empty answer is no list; white space, `null` and an object raise, and check() logs the cause
    let parse = |t: String| -> Result<Value, String> {
        if t.is_empty() {
            return Ok(json!([]));
        }
        let v: Value = serde_json::from_str(&t).map_err(|e| format!("gh answered text that is not JSON: {e}"))?;
        if v.is_array() {
            Ok(v)
        } else {
            Err(format!("gh answered {} where a list of runs was expected", match &v { Value::Null => "null".to_string(), Value::Object(_) => "an object".into(), o => o.to_string() }))
        }
    };
    let runs = parse(api.read(&args(format!("repos/{repo}/commits/{sha}/check-runs?per_page=100"), ".check_runs"))?)?;
    static ACTIONS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let actions = ACTIONS.get_or_init(|| Regex::new(r"/actions/runs/\d+/job/\d+").expect("static pattern"));
    let mut rows: Vec<CiJob> = vec![];
    for r in super::jv::list(&runs) {
        if CI_FAILED.contains(&s(get(r, "conclusion"))) {
            let url = match s(get(r, "html_url")) {
                "" => String::new(),
                u => u.to_string(),
            };
            rows.push(CiJob { id: get(r, "id").clone(), name: s(get(r, "name")).to_string(), url, actions: actions.is_match(s(get(r, "details_url"))), reason: None });
        }
    }
    let statuses = parse(api.read(&args(format!("repos/{repo}/commits/{sha}/statuses?per_page=100"), "."))?)?;
    let mut seen: Vec<String> = vec![];
    for st in super::jv::list(&statuses) {
        let c = s(get(st, "context")).to_string();
        if seen.contains(&c) {
            continue; // the newest state of each context decides
        }
        seen.push(c.clone());
        if matches!(s(get(st, "state")), "failure" | "error") {
            rows.push(CiJob { id: json!(format!("status:{c}")), name: c, url: s(get(st, "target_url")).to_string(), actions: false, reason: Some("no log: status context".into()) });
        }
    }
    Ok(rows)
}

/// The failed steps' log of one Actions job.
pub fn gh_ci_log(api: &dyn GhApi, repo: &str, job_id: &Value) -> Result<String, LogErr> {
    let Some(id) = int(job_id).filter(|_| repo_ok(repo)) else {
        return Err(LogErr::Unavailable("refusing an unexpected repository or job id".into()));
    };
    api.read(&["run".into(), "view".into(), "--job".into(), id.to_string(), "--repo".into(), repo.into(), "--log-failed".into()]).map_err(LogErr::Unavailable)
}
