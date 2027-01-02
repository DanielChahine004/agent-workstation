//! The upstream-bug ledger (`GET /api/bugs`) and the experimental Geant4 build (`GET /api/exp-build`): job.py `BugLedger` and
//! `exp_build_view`. The ledger is the user's own command (`bugs_ledger_cmd` + `export` or `watchlist`); this crate only runs it.

use super::exec::{capture, Failed};
use super::jv::{get, last_line, list};
use crate::web::assets::sha1_hex;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const XB_FIELDS: [&str; 9] = ["generated", "release_base", "branch", "tip_commit", "tip_date", "install_commit", "n_changes", "n_counted", "counts_by_kind"];
const XB_CHANGE: [&str; 10] = ["row", "commit", "date", "title", "geant4_bugzilla", "bugzilla_note", "review_stage", "kind", "superseded_by_row", "check_against_stock"];

/// The words of a command line, with '...' and "..." quoting (no escapes, no variables).
pub fn split_words(cmd: &str) -> Result<Vec<String>, String> {
    let (mut out, mut cur, mut quote, mut any) = (vec![], String::new(), None::<char>, false);
    for c in cmd.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if quote.is_some() {
        return Err(format!("the ledger command has an unclosed quote: {cmd}"));
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

/// The ledger command with `arg` (`export` or `watchlist`) appended; Err when none is configured.
pub fn ledger_argv(cmd: Option<&str>, arg: &str) -> Result<Vec<String>, String> {
    let Some(c) = cmd else { return Err("no ledger found on this machine".into()) };
    let mut w = split_words(c)?;
    if w.is_empty() {
        return Err("no ledger found on this machine".into());
    }
    w.push(arg.into());
    Ok(w)
}

/// Run the ledger: stdout on success, else the reason in plain words.
pub fn run_ledger(argv: &[String], secs: f64) -> Result<String, String> {
    let mut c = Command::new(crate::core::testrun::program(&argv[0])?);
    c.args(&argv[1..]);
    match capture(&mut c, secs) {
        Ok(d) if d.code == Some(0) => Ok(String::from_utf8_lossy(&d.stdout).into_owned()),
        Ok(d) => Err(last_line(&String::from_utf8_lossy(&d.stderr), &format!("exit {}", match d.code { Some(c) => c.to_string(), None => "signal".into() }), 200)),
        Err(Failed::TimedOut) => Err("the ledger took too long to answer".into()),
        Err(Failed::Spawn(m)) if m == "No such file or directory" => Err("no ledger found on this machine".into()),
        Err(Failed::Spawn(m)) => Err(m),
        Err(Failed::Io(m)) => Err(m),
    }
}

#[derive(Default)]
struct Cache {
    body: Option<String>,
    etag: Option<String>,
    error: Option<String>,
    t: Option<Instant>,
    running: bool,
}

/// `ledger export` run in a background thread at most every `ttl` seconds (and on the first request), with a timeout; the last good
/// answer is kept, so a slow or failing ledger never blocks a request.
pub struct BugLedger {
    argv: Result<Vec<String>, String>,
    ttl: Duration,
    timeout: f64,
    first_wait: Duration,
    c: Arc<(Mutex<Cache>, Condvar)>,
}

impl BugLedger {
    pub fn new(cmd: Option<&str>) -> BugLedger {
        BugLedger { argv: ledger_argv(cmd, "export"), ttl: Duration::from_secs(30), timeout: 10.0, first_wait: Duration::from_secs(3), c: Arc::new((Mutex::new(Cache::default()), Condvar::new())) }
    }

    pub fn with_times(mut self, ttl: f64, timeout: f64, first_wait: f64) -> BugLedger {
        self.ttl = Duration::from_secs_f64(ttl);
        self.timeout = timeout;
        self.first_wait = Duration::from_secs_f64(first_wait);
        self
    }

    fn finish(c: &(Mutex<Cache>, Condvar), r: Result<String, String>) {
        let mut g = c.0.lock().expect("ledger lock");
        match r {
            Ok(body) => {
                if g.body.as_deref() != Some(body.as_str()) {
                    g.etag = Some(sha1_hex(&[body.as_bytes()])[..16].to_string());
                    g.body = Some(body);
                }
                g.error = None;
            }
            Err(e) => g.error = Some(e),
        }
        g.running = false;
        c.1.notify_all();
    }

    fn run(argv: &[String], timeout: f64) -> Result<String, String> {
        let out = run_ledger(argv, timeout)?;
        let doc: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        if !matches!(get(&doc, "entries"), Value::Array(_)) || !doc.is_object() {
            return Err("unexpected ledger output".into());
        }
        // job.py: json.dumps(doc, separators=(",", ":")): ASCII only, numbers as Python writes them; the version hashes this text
        Ok(crate::web::docs::util::py_dumps_compact(&doc))
    }

    /// (etag, body bytes): the ledger JSON, or `{"error": "..."}` while none has loaded.
    pub fn get(&self) -> (String, Vec<u8>) {
        if crate::core::state::is_shadow() {
            // a preview runs no configured command: the ledger is trusted to stay read-only only on the live server
            let err = "preview: not run";
            return (sha1_hex(&[err.as_bytes()])[..16].to_string(), serde_json::to_vec(&json!({"error": err})).expect("JSON serialises"));
        }
        let mut g = self.c.0.lock().expect("ledger lock");
        let stale = g.t.is_none_or(|t| t.elapsed() >= self.ttl);
        if stale && !g.running {
            match &self.argv {
                Err(e) => {
                    g.t = Some(Instant::now());
                    g.error = Some(e.clone());
                }
                Ok(argv) => {
                    g.t = Some(Instant::now());
                    g.running = true;
                    let (c, argv, to) = (Arc::clone(&self.c), argv.clone(), self.timeout);
                    std::thread::spawn(move || {
                        let r = BugLedger::run(&argv, to);
                        BugLedger::finish(&c, r);
                    });
                }
            }
        }
        if g.body.is_none() && g.running {
            // only the very first answer waits; later ones never do
            g = self.c.1.wait_timeout_while(g, self.first_wait, |x| x.running).expect("ledger lock").0;
        }
        match (&g.body, &g.etag) {
            (Some(b), Some(t)) => (t.clone(), b.clone().into_bytes()),
            _ => {
                let err = match &g.error {
                    Some(e) => e.clone(),
                    None => "the ledger is still loading".into(),
                };
                (sha1_hex(&[err.as_bytes()])[..16].to_string(), serde_json::to_vec(&json!({"error": err})).expect("JSON serialises"))
            }
        }
    }
}

fn py_error_name(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::IsADirectory => "IsADirectoryError",
        std::io::ErrorKind::NotADirectory => "NotADirectoryError",
        std::io::ErrorKind::InvalidData => "UnicodeDecodeError",
        _ => "OSError",
    }
}

/// The experimental Geant4 build for the Bugs & PRs sheet. Unset: `{"configured": false}`. Missing, unreadable or not schema 1:
/// `{"configured": true, "error": why}`. Else `{"configured": true, "build": ...}`.
pub fn exp_build_view(path: Option<&Path>) -> Value {
    let Some(path) = path else { return json!({"configured": false}) };
    let p = path.display();
    let err = |m: String| json!({"configured": true, "error": m});
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return err(format!("the build file {p} does not exist")),
        Err(e) => return err(format!("the build file {p} could not be read ({})", py_error_name(&e))),
    };
    let d: Value = match serde_json::from_str(&text) {
        Ok(d) => d,
        Err(e) => {
            drop(e);
            return err(format!("the build file {p} could not be read (JSONDecodeError)"));
        }
    };
    let schema_one = match get(&d, "schema") {
        Value::Number(n) => n.as_f64() == Some(1.0),
        Value::Bool(b) => *b,
        _ => false,
    };
    if !d.is_object() || !schema_one {
        return err(format!("the build file {p} is not in the expected format (schema 1)"));
    }
    let miss: Vec<&str> = XB_FIELDS.iter().cloned().chain(["changes"]).filter(|k| d.get(*k).is_none()).collect();
    if !miss.is_empty() {
        return err(format!("the build file {p} lacks {}", miss.join(", ")));
    }
    let ch = get(&d, "changes");
    let ok = match ch {
        Value::Array(a) => a.iter().all(|c| c.is_object() && ["commit", "title", "kind"].iter().all(|k| matches!(get(c, k), Value::String(_)))),
        _ => false,
    };
    if !ok {
        return err(format!("the build file {p} has a change without a commit, title or kind"));
    }
    let mut build = Map::new();
    for k in XB_FIELDS {
        build.insert(k.into(), d[k].clone());
    }
    build.insert("changes".into(), Value::Array(list(ch).iter().map(|c| Value::Object(XB_CHANGE.iter().map(|k| (k.to_string(), get(c, k).clone())).collect())).collect()));
    json!({"configured": true, "build": build})
}
