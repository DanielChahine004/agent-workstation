//! The agents list: one record per live Claude Code session, built from the session registries (`<claude home>/sessions/<pid>.json`)
//! and the transcripts, plus sessions that ended (kept as idle for a day), sessions only the desktop app knows, and edit collisions
//! between agents (job.py `Agents`, `_registry`, `_record`, `_phase2`, `scan`, `hook`). Read-only on Claude's files.

use super::project::{compact_flag, is_note, Places};
use super::who::{norm, title_match};
use super::text::{doing_phrase, is_live, plain_needs, plain_summary, step_phrase, truthy};
use super::title::{is_retired, Titles};
use super::transcript::{ts, Ord, Sess, SubMeta, TxFile, Which, SUB_TAIL, TX_TAIL};
use super::waits::{first_live_wait, resolve_wait, wait_owners, wait_procs_now, wait_unnamed};
use crate::cli::text::fail_kind;
use crate::core::fallback;
use crate::core::state::{write_atomic, FileLock, Mode, State};
use crate::run::reason::clip;
use crate::web::labels::nice_job;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Registry rescan and transcript stat interval.
pub const AG_SCAN_S: f64 = 2.0;
const DESK_SCAN_S: f64 = 30.0;
/// An ended session stays listed as idle this long.
const GONE_KEEP_S: f64 = 86400.0;
const REPL_MAX: usize = 500;
const SUB_RECENT_S: f64 = 2.0 * 3600.0;
const HELPERS_MAX: usize = 12;

fn rx_git() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bgit\b(?:\s+-C\s+\S+)?\s+(?:commit|push)\b").expect("fixed pattern"))
}

fn helper_type(t: &str) -> String {
    match t {
        "Explore" => "Searching".into(),
        "Plan" => "Planning".into(),
        "general-purpose" => "Helper".into(),
        "fork" => "Copy of this chat".into(),
        x => x.to_string(),
    }
}

struct Hook {
    t: f64,
    msg: String,
}

#[derive(Default)]
struct Meta {
    /// The ids of the sessions the last scan knew: the hook endpoint answers from this, never waiting for a scan.
    known: HashSet<String>,
    hooks: Ord<Hook>,
    compacting: Ord<f64>,
    needs_q: Vec<(String, String)>,
    dirty: bool,
}

struct Desk {
    archived: bool,
    ids: Vec<String>,
    id: String,
    title: Option<String>,
    name: String,
    cwd: String,
    t: f64,
    started: f64,
    model: Option<String>,
    summary: Option<String>,
}

type DeskEntry = (i128, Option<Desk>);

/// Windows process ids from `tasklist.exe`, read off the sampler thread at most once a minute.
#[derive(Default)]
struct WinPids {
    pids: Option<HashSet<u32>>,
    t: f64,
    busy: bool,
}

struct Inner {
    sess: Ord<Sess>,
    regcache: HashMap<(String, u32), (i128, Value)>,
    changed: HashSet<String>,
    windows: HashMap<String, Value>,
    settings_m: Option<i128>,
    settings_next: f64,
    last_scan: f64,
    by_seen: Ord<Ord<Vec<String>>>,
    proc_waits: HashMap<String, Vec<String>>,
    out: Option<(Vec<Value>, Vec<Value>)>,
    perf: VecDeque<f64>,
    calls: (u64, f64),
    first_ms: Option<f64>,
    gone: Ord<Value>,
    replaced: HashSet<String>,
    repl: Ord<String>,
    repl_pub: HashMap<String, String>,
    desk: Vec<(PathBuf, DeskEntry)>,
    desk_t: f64,
    reg: Ord<(String, Value)>,
    homes: Option<(std::time::Instant, HashMap<String, Vec<String>>)>,
    roster: Option<(std::time::Instant, Vec<RosterProject>)>,
    delivery: (i128, HashSet<String>),
    bad: usize,
    /// `(host, file, cause)` of each session registry file that could not be read or parsed at the last registry pass (after one retry).
    bad_reg: Vec<(String, PathBuf, String)>,
    /// Registry entries of local agents whose process is gone: `(session id, host, entry)`.
    dead_local: Vec<(String, String, Value)>,
    /// The same for the desktop app's session files.
    bad_desk: BTreeMap<PathBuf, String>,
}

pub struct Agents {
    pub places: Arc<Places>,
    state: State,
    inner: Mutex<Inner>,
    meta: Mutex<Meta>,
    win: Arc<Mutex<WinPids>>,
    titles: Mutex<Titles>,
}

fn s_of<'a>(v: &'a Value, k: &str) -> &'a str {
    // fallback: Python's `d.get(k)` on a registry entry: a missing or non-text field reads as empty
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn mtime_ns(p: &Path) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?; // fallback: Python does the same: a file that cannot be stat'ed is skipped
    Some(m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128)
}

fn num(v: Option<&Value>) -> f64 {
    // fallback: Python's `d.get(k) or 0`: a missing number is 0
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

/// Python's `Path(cwd).name` after replacing backslashes: the last part.
fn cwd_name(cwd: &str) -> String {
    cwd.replace('\\', "/").trim_end_matches('/').rsplit('/').next().expect("rsplit yields a piece").to_string()
}

/// The project name a session without tool use is shown under: its folder, unless that is a plain home or a dated scratch folder.
/// `(row title, project)` of a roster row that names a project folder.
type RosterProject = (String, String);

/// The project the roster gives the session called `name`: from the rows of exactly its title, else from those whose title
/// matches it; None when they disagree, or the session is retired.
fn roster_project(roster: &[RosterProject], name: &str) -> Option<String> {
    if is_retired(name) {
        return None;
    }
    let hits: Vec<&RosterProject> = roster.iter().filter(|r| title_match(&r.0, name)).collect();
    let exact: Vec<&&RosterProject> = hits.iter().filter(|r| norm(&r.0) == norm(name)).collect();
    let mut found: Vec<&String> = if exact.is_empty() { hits.iter().map(|r| &r.1).collect() } else { exact.iter().map(|r| &r.1).collect() };
    found.dedup();
    match found.as_slice() {
        [one] => Some((*one).clone()),
        _ => None,
    }
}

fn top_from_cwd(cwd: &str) -> Option<String> {
    static D: OnceLock<Regex> = OnceLock::new();
    let n = cwd_name(cwd);
    let dated = D.get_or_init(|| Regex::new(r"\d{4}[-_]\d{2}[-_]\d{2}").expect("fixed pattern"));
    if n.is_empty() || n == "h" || n == "Code" || n == "Desktop" || dated.is_match(&n) {
        None
    } else {
        Some(n)
    }
}

fn counter_top(items: Vec<(String, usize)>, n: usize) -> Vec<(String, usize)> {
    let mut v = items;
    v.sort_by_key(|a| std::cmp::Reverse(a.1)); // stable: first seen wins a tie, as Counter.most_common
    v.truncate(n);
    v
}

impl Agents {
    pub fn new(places: Arc<Places>, state: State) -> Agents {
        let a = Agents {
            places,
            state,
            inner: Mutex::new(Inner {
                sess: Ord::default(),
                regcache: HashMap::new(),
                changed: HashSet::new(),
                windows: HashMap::new(),
                settings_m: None,
                settings_next: 0.0,
                last_scan: 0.0,
                by_seen: Ord::default(),
                proc_waits: HashMap::new(),
                out: None,
                perf: VecDeque::new(),
                calls: (0, 0.0),
                first_ms: None,
                gone: Ord::default(),
                replaced: HashSet::new(),
                repl: Ord::default(),
                repl_pub: HashMap::new(),
                desk: vec![],
                desk_t: 0.0,
                reg: Ord::default(),
                homes: None,
                roster: None,
                delivery: (0, HashSet::new()),
                bad: 0,
                bad_reg: vec![],
                dead_local: vec![],
                bad_desk: BTreeMap::new(),
            }),
            meta: Mutex::new(Meta::default()),
            win: Arc::new(Mutex::new(WinPids::default())),
            titles: Mutex::default(),
        };
        a.load_files();
        a
    }

    fn gone_path(&self) -> PathBuf {
        self.state.dir().join("agents_gone.json")
    }
    fn repl_path(&self) -> PathBuf {
        self.state.dir().join("agents_replaced.json")
    }
    fn owners_path(&self) -> PathBuf {
        self.state.dir().join("job-owners.json")
    }

    /// Reads `agents_gone.json`, `agents_replaced.json` and `job-owners.json`; a file that is missing or damaged starts empty (Python's
    /// own tolerant readers; the next write replaces it).
    fn load_files(&self) {
        let mut g = self.inner.lock().expect("agents lock");
        let rd = |p: &Path| -> Option<Value> {
            match std::fs::read_to_string(p) {
                Ok(t) => match serde_json::from_str::<Value>(&t) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        fallback::used_once(&p.display().to_string(), "agents state file", e, "an empty list");
                        None
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    fallback::used_once(&p.display().to_string(), "agents state file", e, "an empty list");
                    None
                }
            }
        };
        if let Some(Value::Object(m)) = rd(&self.gone_path()) {
            for (k, v) in m {
                if v.is_object() && v.get("status_t").is_some() {
                    g.gone.insert(k, v);
                }
            }
        }
        g.repl = read_repl(&rd(&self.repl_path()));
        if let Some(Value::Object(m)) = rd(&self.owners_path()) {
            for (by, d) in m {
                if let Value::Object(d) = d {
                    let mut o = Ord::default();
                    for (s, v) in d {
                        if let Value::Array(a) = v {
                            o.insert(s, a.into_iter().filter_map(|x| x.as_str().map(String::from)).collect());
                        }
                    }
                    g.by_seen.insert(by, o);
                }
            }
        }
    }

    // ---- liveness

    fn tasklist_exe(&self) -> Option<PathBuf> {
        let (_, home) = self.places.claude_homes.iter().find(|(h, _)| h == "windows")?;
        let mut it = home.components();
        // `/mnt/<drive>/...`: the Windows system folder is on the same drive
        let (a, b, c) = (it.next()?, it.next()?, it.next()?);
        Some(PathBuf::from(a.as_os_str()).join(b.as_os_str()).join(c.as_os_str()).join("Windows/System32/tasklist.exe"))
    }

    fn kick_tasklist(&self, first: bool) {
        let Some(exe) = self.tasklist_exe() else { return };
        let now = crate::core::when::now();
        {
            let mut w = self.win.lock().expect("tasklist lock");
            if w.busy || (w.t != 0.0 && now - w.t < 60.0) {
                return;
            }
            w.busy = true;
            w.t = now;
        }
        let win = self.win.clone();
        let h = std::thread::spawn(move || {
            let r = std::process::Command::new(&exe).args(["/FO", "CSV", "/NH"]).output();
            let mut w = win.lock().expect("tasklist lock");
            match r {
                Ok(o) => {
                    let pids: HashSet<u32> = String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.split("\",\"").nth(1)?.parse().ok()).collect(); // fallback: a line that holds no pid is not a process row
                    if !pids.is_empty() {
                        w.pids = Some(pids);
                    }
                }
                Err(e) => eprintln!("agents: tasklist.exe failed: {e:?}"),
            }
            w.t = crate::core::when::now();
            w.busy = false;
        });
        if first {
            // the first scan waits briefly for the process list
            for _ in 0..20 {
                if h.is_finished() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] // macOS does not compare the registry's `procStart` (`d`)
    fn alive(&self, host: &str, pid: u32, d: &Value) -> bool {
        // macOS has no /proc and no kernel start time in the process table `ps` reads: a session is alive while its pid runs
        // (a reused pid is not told apart there)
        #[cfg(not(target_os = "linux"))]
        if host == "wsl" {
            return match crate::run::ptable::cmdline(i32::try_from(pid).expect("a pid fits an i32")) {
                Ok(argv) => argv.is_some(),
                Err(e) => {
                    crate::core::fallback::used("process table", format!("pid {pid}: {e}"), "the session counted as ended");
                    false
                }
            };
        }
        #[cfg(target_os = "linux")]
        if host == "wsl" {
            let stat = format!("/proc/{pid}/stat");
            let Some(t) = crate::core::fallback::gone(std::fs::read_to_string(&stat), "process table", std::path::Path::new(&stat)) else { return false };
            let Some(st) = t.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(19).map(String::from)) else { return false };
            // a local agent that has died but is still in the table (not yet reaped) is dead
            if d["entrypoint"] == "local-agent" && t.rsplit_once(')').is_some_and(|(_, r)| matches!(r.split_whitespace().next(), Some("Z" | "X"))) {
                return false;
            }
            // the kernel start time: a reused PID has another one
            return match d.get("procStart") {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => *s == st,
                Some(v) => *v == st,
            };
        }
        let w = self.win.lock().expect("tasklist lock");
        w.pids.as_ref().is_none_or(|p| p.contains(&pid))
    }

    fn registry(&self, g: &mut Inner) -> Ord<(String, Value)> {
        let mut live: Ord<(String, Value)> = Ord::default();
        g.changed.clear();
        g.bad_reg.clear();
        g.dead_local.clear();
        for (host, home) in self.places.session_homes() {
            let root = home.join("sessions");
            let rd = match std::fs::read_dir(&root) {
                Ok(rd) => rd,
                // fallback: Python does the same: a home with no sessions folder has no sessions
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    g.bad_reg.push((host.clone(), root.clone(), format!("cannot list the sessions folder: {e}")));
                    continue;
                }
            };
            let mut names: Vec<String> = vec![];
            for e in rd {
                match e {
                    Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
                    Err(e) => g.bad_reg.push((host.clone(), root.clone(), format!("cannot read an entry of the sessions folder: {e}"))),
                }
            }
            names.sort();
            for n in names {
                // never opens the *.key files
                let Some(pid) = n.strip_suffix(".json").and_then(|s| if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) { s.parse::<u32>().ok() } else { None }) else { continue }; // fallback: a file name that is not a process number is not a session file
                let p = root.join(&n);
                let Some(m) = mtime_ns(&p) else {
                    // a file that vanished since the listing is gone; one that cannot be looked at is shown
                    if let Err(e) = std::fs::metadata(&p) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            g.bad_reg.push((host.clone(), p.clone(), format!("cannot stat: {e}")));
                        }
                    }
                    continue;
                };
                let key = (host.clone(), pid);
                let cached = g.regcache.get(&key).filter(|c| c.0 == m).map(|c| c.1.clone());
                let d = match cached {
                    Some(d) => d,
                    None => {
                        // a file caught half-written reads whole a moment later: one retry, then the file is shown as an agent row with its error
                        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("cannot read: {e}")).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| format!("not valid JSON: {e}")));
                        let d = match read(&p).or_else(|_| {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            read(&p)
                        }) {
                            Ok(d) => d,
                            Err(why) => {
                                g.bad_reg.push((host.clone(), p.clone(), why));
                                continue;
                            }
                        };
                        g.regcache.insert(key, (m, d.clone()));
                        if d.is_object() {
                            g.changed.insert(s_of(&d, "sessionId").to_string());
                        }
                        d
                    }
                };
                let sid = s_of(&d, "sessionId");
                let session = d.is_object() && !sid.is_empty() && !is_classifier_session(&d);
                let alive = session && self.alive(host, pid, &d);
                if session && !alive && d["entrypoint"] == "local-agent" {
                    g.dead_local.push((sid.to_string(), host.clone(), d.clone())); // its files stay: it is listed as ended
                }
                if alive {
                    // one session open in two processes: the one that waits for the user is shown (a link to the other would open a chat
                    // without the question), then the one with a claude.ai link, then the one started last
                    let rank = |d: &Value| (s_of(d, "status") == "waiting", truthy(d.get("bridgeSessionId")), d.get("startedAt").and_then(Value::as_f64).unwrap_or(0.0)); // fallback: an entry with no start time counts as the oldest
                    if live.get(sid).is_none_or(|(_, kept)| rank(&d) >= rank(kept)) {
                        live.insert(sid.to_string(), (host.clone(), d.clone()));
                    }
                }
            }
        }
        live
    }

    // ---- transcripts

    fn find(&self, s: &mut Sess, now: f64) {
        if s.main.is_some() || now < s.next_find {
            return;
        }
        let slug: String = s.reg.get("cwd").and_then(Value::as_str).unwrap_or("").chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect(); // fallback: Python does the same: no cwd gives the slug of an empty folder
        let mut homes: Vec<&PathBuf> = self.places.session_homes().filter(|(h, _)| *h == s.host).map(|(_, p)| p).collect();
        homes.extend(self.places.session_homes().filter(|(h, _)| *h != s.host).map(|(_, p)| p));
        for r in &homes {
            let p = r.join("projects").join(&slug).join(format!("{}.jsonl", s.id));
            if p.exists() {
                s.main = Some(TxFile::new(p, false));
                return;
            }
        }
        for r in &homes {
            if let Ok(rd) = std::fs::read_dir(r.join("projects")) { // fallback: a home with no projects folder has no transcripts to scan
                for e in rd.flatten() { // fallback: a project folder entry that cannot be read is left out
                    let p = e.path().join(format!("{}.jsonl", s.id));
                    if p.exists() {
                        s.main = Some(TxFile::new(p, false));
                        return;
                    }
                }
            }
        }
        s.next_find = now + 30.0;
    }

    fn follow(&self, s: &mut Sess, mono: f64, changed: &HashSet<String>) {
        self.find(s, mono);
        let Some(f) = &s.main else { return };
        let idle = s.status() == Some("idle");
        let main_path = f.path.clone();
        if mono >= s.next_follow || changed.contains(&s.id) {
            s.next_follow = mono + (if idle { 10.0 } else { AG_SCAN_S }) - 0.2;
            match std::fs::metadata(&main_path) {
                Ok(m) => {
                    if m.len() as i64 != s.main.as_ref().expect("main").size {
                        match s.pump(&self.places, Which::Main, m.len(), TX_TAIL) {
                            Ok(()) => s.read_error = None,
                            Err(e) => {
                                eprintln!("agents: {}: cannot read {}: {e}", s.id, main_path.display());
                                s.read_error = Some(format!("{}: cannot read: {e}", main_path.display())); // served in the agent's row
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("agents: {}: cannot stat {}: {e}", s.id, main_path.display());
                    s.read_error = Some(format!("{}: cannot stat: {e}", main_path.display())); // served in the agent's row
                }
            }
        }
        if mono >= s.sub_listed {
            // subagent transcripts live in <session>/subagents/
            s.sub_listed = mono + (if idle { 60.0 } else { 10.0 }) + (std::process::id() % 5) as f64;
            let sdir = main_path.parent().expect("a transcript has a folder").join(&s.id).join("subagents");
            let names: Vec<String> = match std::fs::read_dir(&sdir) {
                Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("agent-") && n.ends_with(".jsonl")).collect(), // fallback: a subagent folder entry that cannot be read is left out
                Err(_) => vec![], // fallback: Python does the same: a session with no subagents folder has none
            };
            s.n_subs = names.len();
            let mut names = names;
            names.sort();
            for n in names {
                let p = sdir.join(&n);
                if !s.subs.iter().any(|f| f.path == p) {
                    s.subs.push(TxFile::new(p, true));
                }
            }
        }
        for i in 0..s.subs.len() {
            if mono < s.subs[i].next_stat {
                continue;
            }
            let p = s.subs[i].path.clone();
            let Ok(m) = std::fs::metadata(&p) else { // fallback: a subagent file that cannot be read is looked at again in a minute
                s.subs[i].next_stat = mono + 60.0;
                continue;
            };
            let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64()); // fallback: an unreadable modification time reads as the epoch, the oldest possible
            s.subs[i].mtime = mt;
            let age = crate::core::when::now() - mt;
            s.subs[i].next_stat = mono + if age < 900.0 { AG_SCAN_S - 0.2 } else { 60.0 + (std::process::id() % 30) as f64 };
            if age < SUB_RECENT_S && m.len() as i64 != s.subs[i].size {
                if let Err(e) = s.pump(&self.places, Which::Sub(i), m.len(), SUB_TAIL) {
                    eprintln!("agents: {}: cannot read {}: {e}", s.id, p.display());
                    s.sub_errors.insert(p.clone(), format!("{}: cannot read: {e}", p.display())); // served in the agent's row; left for the next scan
                } else {
                    s.sub_errors.remove(&p);
                }
            }
        }
        let now = crate::core::when::now();
        s.sub_active = s.subs.iter().filter(|f| now - f.mtime < 600.0).count();
    }

    // ---- records

    fn load_settings(&self, g: &mut Inner, mono: f64) {
        if mono < g.settings_next {
            return;
        }
        g.settings_next = mono + 10.0;
        let Some((_, home)) = self.places.claude_homes.iter().find(|(h, _)| h == "windows").or(self.places.claude_homes.first()) else { return };
        let p = home.join("settings.json");
        let Some(m) = mtime_ns(&p) else { return };
        if g.settings_m == Some(m) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { return }; // fallback: Python does the same: unreadable settings leave the last windows in place
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return }; // fallback: Python does the same: damaged settings leave the last windows in place
        let ms = v.get("modelSettings").and_then(Value::as_object).cloned().unwrap_or_default(); // fallback: Python does the same: no modelSettings means no windows
        g.windows = ms.into_iter().filter(|(_, v)| v.is_object()).map(|(k, v)| (k, v.get("autoCompactWindow").cloned().unwrap_or(Value::Null))).collect(); // fallback: a model with no autoCompactWindow has none
        g.settings_m = Some(m);
    }

    fn window(g: &Inner, model: Option<&str>) -> Option<Value> {
        let m = model.filter(|m| !m.is_empty())?;
        let w = |k: &str| g.windows.get(k).filter(|v| truthy(Some(v))).cloned();
        w(m).or_else(|| w(m.split('[').next().expect("split yields a piece")))
    }

    /// The auto-compact window in tokens, or None (unset, or "auto": Claude Code picks it, so no number is known).
    fn limit(g: &Inner, model: Option<&str>) -> Option<Value> {
        Self::window(g, model).filter(|w| w.as_f64().is_some_and(|x| x > 0.0) && !w.is_boolean())
    }

    /// The one rule for a session's name: the title its transcript holds, else the desktop app's, else the registry's name, else the
    /// folder, else the id.
    fn name_of(&self, g: &Inner, sid: &str, r: &Value) -> String {
        if let Some(t) = self.titles.lock().expect("titles lock").of(&self.places, sid) {
            return t;
        }
        let host = r.get("hostSessionId").and_then(Value::as_str).filter(|h| !h.is_empty());
        for (f, (_, info)) in &g.desk {
            if let Some(i) = info.as_ref().filter(|i| !i.archived && i.title.is_some()) {
                let stem = f.file_stem().map(|s| s.to_string_lossy().into_owned());
                if i.id == sid || (host.is_some() && stem.as_deref() == host) {
                    return i.title.clone().expect("checked");
                }
            }
        }
        let name = r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty());
        let cwd = cwd_name(s_of(r, "cwd"));
        name.map(String::from).unwrap_or(if cwd.is_empty() { sid.chars().take(8).collect() } else { cwd }) // fallback: Python does the same: no name shows the folder, then the id
    }

    fn sub_meta(&self, s: &mut Sess, path: &Path) {
        if let Some(m) = s.hl_meta.get(path) {
            if m.retry.is_none_or(|r| std::time::Instant::now() < r) {
                return;
            }
        }
        let meta_path = {
            let n = path.file_name().expect("a transcript has a name").to_string_lossy().into_owned();
            path.with_file_name(format!("{}.meta.json", n.trim_end_matches(".jsonl")))
        };
        let meta: Value = std::fs::read_to_string(&meta_path).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object).unwrap_or_else(|| json!({})); // fallback: Python does the same: a meta file not written yet (or an older format) reads as empty and is looked at again in a minute
        let tu = meta.get("toolUseId").and_then(Value::as_str).map(String::from);
        let from_tu = tu.as_deref().and_then(|t| s.hl_tu.get(t)).cloned();
        let mut started = from_tu.as_ref().map(|x| x.0);
        if started.is_none() {
            // the first line's own timestamp
            if let Ok(f) = std::fs::File::open(path) { // fallback: a transcript that cannot be opened has no first line time
                use std::io::Read;
                let mut buf = vec![];
                if f.take(256 << 10).read_to_end(&mut buf).is_ok() { // fallback: a transcript that cannot be read has no first line time
                    let text = String::from_utf8_lossy(&buf);
                    started = Regex::new(r#""timestamp":"([^"]+)""#).expect("fixed pattern").captures(&text).and_then(|c| ts(Some(&c[1])));
                }
            }
        }
        let typ = meta.get("agentType").and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from).or(from_tu.map(|x| x.1).filter(|t| !t.is_empty()));
        let desc = meta.get("description").map(|d| if truthy(Some(d)) { d.as_str().map_or_else(|| d.to_string(), String::from) } else { "A helper agent".into() }).unwrap_or_else(|| "A helper agent".into()); // fallback: Python does the same: no description names the helper "A helper agent"
        let m = SubMeta {
            title: clip(&desc, 90),
            model: meta.get("model").and_then(Value::as_str).map(String::from),
            typ: typ.map_or("Helper".to_string(), |t| helper_type(&t)), // fallback: a subagent with no type shows as Helper
            tu,
            started,
            retry: if meta.as_object().is_some_and(Map::is_empty) { Some(std::time::Instant::now() + std::time::Duration::from_secs(60)) } else { None },
        };
        s.hl_meta.insert(path.to_path_buf(), m);
    }

    fn shell_state(s: &Sess, id: &str, started: f64, now: f64) -> &'static str {
        if let Some(e) = s.hl_end.get(id) {
            return e.1;
        }
        let born = num(s.reg.get("startedAt")) / 1000.0; // shells of an earlier run of this session died with it
        // no end seen after a day: its notification was lost
        if started < born - 5.0 || now - started > 86400.0 {
            "done"
        } else {
            "running"
        }
    }

    fn live_shells(s: &Sess, now: f64) -> Vec<&super::transcript::Shell> {
        s.hl_shell.iter().filter(|(id, sh)| Self::shell_state(s, id, sh.started, now) == "running").map(|(_, sh)| sh).collect()
    }

    fn scan_waits(&self, g: &mut Inner, now: f64) {
        let mut ss = vec![];
        for (_, s) in g.sess.iter() {
            let mut cmds: Vec<Option<String>> = Self::live_shells(s, now).iter().map(|x| x.inp.get("command").and_then(Value::as_str).map(String::from)).collect();
            if s.status() != Some("idle") {
                cmds.extend(s.pending.iter().map(|(_, e)| e.inp.as_ref().and_then(|i| i.get("command")).and_then(Value::as_str).map(String::from)));
            }
            let pid = if s.host == "wsl" { s.reg.get("pid").and_then(Value::as_u64).map(|p| p as u32) } else { None };
            ss.push((s.id.clone(), pid, cmds.into_iter().flatten().collect::<Vec<_>>())); // fallback: a shell with no command text has no command to wait on
        }
        g.proc_waits = wait_owners(&wait_procs_now(), &ss);
    }

    fn helpers(&self, s: &mut Sess, now: f64, jobs: &[Value]) -> Vec<Value> {
        let mut out: Vec<Value> = vec![];
        let mut subs: Vec<usize> = (0..s.subs.len()).collect();
        subs.sort_by(|a, b| s.subs[*b].mtime.total_cmp(&s.subs[*a].mtime));
        subs.truncate(HELPERS_MAX);
        for i in subs {
            let p = s.subs[i].path.clone();
            let mtime = s.subs[i].mtime;
            self.sub_meta(s, &p);
            let m = s.hl_meta.get(&p).expect("sub_meta stored it");
            let name = p.file_name().expect("name").to_string_lossy().into_owned();
            let aid = name.trim_start_matches("agent-").trim_end_matches(".jsonl").to_string();
            let h = s.hl_sub.get(&aid);
            let last = h.map_or(0.0, |h| h.t).max(if h.is_none() { mtime } else { 0.0 }); // fallback: a subagent with no hook record has no hook time, so its file change time is used
            let e = s.hl_end.get(&aid).or_else(|| m.tu.as_deref().and_then(|t| s.hl_end.get(t)));
            let (state, ended): (&str, Option<f64>) = if let Some(e) = e.filter(|e| e.0 >= last - 2.0) {
                (e.1, Some(e.0))
            } else if h.is_some_and(|h| h.ended) {
                ("done", Some(h.expect("checked").t))
            } else if now - (if mtime != 0.0 { mtime } else { now }) > 1800.0 {
                // no word for half an hour: treat as over
                ("done", Some(mtime))
            } else {
                ("running", None)
            };
            let phrase = match (state, h.and_then(|h| h.tool.as_deref().map(|t| (t, &h.inp)))) {
                ("running", Some((t, inp))) => doing_phrase(t, inp, jobs),
                _ => String::new(), // fallback: a subagent that is not running has no doing phrase
            };
            out.push(json!({"kind": "subagent", "title": m.title, "type": m.typ,
                "model": h.and_then(|h| h.model.clone()).or_else(|| m.model.clone()), "state": state,
                "started": m.started.filter(|x| *x != 0.0).map(|x| x.round_ties_even() as i64),
                "ended": ended.filter(|x| *x != 0.0).map(|x| x.round_ties_even() as i64),
                "now": phrase, "ctx": h.and_then(|h| h.ctx)}));
        }
        for (id, sh) in s.hl_shell.iter() {
            let e = s.hl_end.get(id);
            let title = match &sh.desc {
                Some(d) if !d.is_empty() => d.clone(),
                _ => match &sh.tool {
                    Some(t) => doing_phrase(t, &sh.inp, jobs),
                    None => "A background command".into(),
                },
            };
            let cmd = sh.inp.get("command").and_then(Value::as_str).unwrap_or(""); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
            out.push(json!({"kind": "shell", "title": clip(&title, 90), "state": Self::shell_state(s, id, sh.started, now),
                "started": sh.started.round_ties_even() as i64, "ended": e.map(|e| e.0.round_ties_even() as i64), "now": "", "ctx": null,
                "waits": first_live_wait(cmd, jobs)}));
        }
        let key = |x: &Value| {
            let running = x["state"] == "running";
            let t = if running { -num(x.get("started")) } else { -x.get("ended").and_then(Value::as_f64).filter(|e| *e != 0.0).unwrap_or(num(x.get("started"))) }; // fallback: a helper with no end time sorts by its start, as Python's `ended or started`
            (!running, t)
        };
        out.sort_by(|a, b| {
            let (ka, kb) = (key(a), key(b));
            ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
        });
        out.truncate(HELPERS_MAX);
        out
    }

    #[allow(clippy::too_many_lines)]
    #[allow(clippy::too_many_arguments)]
    fn record(&self, g: &Inner, s: &mut Sess, now: f64, jobs: &[Value], by: &HashMap<String, Vec<Value>>, helpers: Vec<Value>, homes: &HashMap<String, Vec<String>>, roster: &[RosterProject]) -> Value {
        let r = s.reg.clone();
        let status = r.get("status").and_then(Value::as_str).map(String::from);
        let name = self.name_of(g, &s.id, &r);
        let tools: Vec<&super::transcript::Event> = s.events.iter().filter(|e| !e.sub).collect();
        let idle = status.as_deref() == Some("idle");
        // an idle session has nothing in flight
        let pend: Vec<&super::transcript::Event> = if idle { vec![] } else { s.pending.iter().map(|(_, e)| e).collect() };
        let mut act = Value::Null;
        let mut ae: Option<&super::transcript::Event> = None;
        if !pend.is_empty() {
            let e = pend.iter().copied().fold(pend[0], |a, b| if b.t > a.t { b } else { a });
            ae = Some(e);
            act = json!({"tool": e.tool, "arg": e.arg, "t": e.t, "pending": true});
        } else if let Some(e) = tools.last() {
            ae = Some(e);
            act = json!({"tool": e.tool, "arg": e.arg, "t": e.t, "pending": false});
        }
        let recent: Vec<Value> = tools.iter().skip(tools.len().saturating_sub(15)).map(|e| {
            let is_p = pend.iter().any(|p| p.id == e.id);
            json!({"tool": e.tool, "arg": e.arg, "t": e.t, "pending": is_p, "phrase": step_phrase(&e.tool, e.inp.as_ref().unwrap_or(&Value::Null), jobs, is_p)}) // fallback: an event with no kept input (a subagent's) has none; the phrase reads null as empty input
        }).collect();
        let mut pc: Vec<(String, usize)> = vec![];
        for e in s.events.iter().filter(|e| e.t >= now - 1800.0) {
            let mut seen: Vec<&String> = vec![];
            for p in &e.projects {
                if !seen.contains(&p) {
                    seen.push(p);
                    match pc.iter_mut().find(|(k, _)| k == p) {
                        Some(x) => x.1 += 1,
                        None => pc.push((p.clone(), 1)),
                    }
                }
            }
        }
        // the hour is counted back from the newest edit, not from now, so an idle session's record does not change as its edits age;
        // the page (and `job mcp`) leave out what is over an hour old
        let newest = s.edits.values().copied().fold(f64::NEG_INFINITY, f64::max);
        let mut edits: Vec<(&String, &f64)> = s.edits.iter().filter(|(_, t)| **t >= newest.min(now) - 3600.0).collect();
        edits.sort_by(|a, b| b.1.total_cmp(a.1).then(a.0.cmp(b.0)));
        edits.truncate(100);
        let edits: Map<String, Value> = edits.into_iter().map(|(p, t)| (p.clone(), json!(t))).collect();
        let git_t = tools.iter().filter(|e| e.tool == "Bash" && rx_git().is_match(e.inp.as_ref().and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or(""))).map(|e| e.t).fold(0.0, f64::max); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
        let mut rel: Vec<(String, usize)> = vec![];
        let mut rel_in: Vec<(&String, &usize)> = s.rel.iter().collect();
        rel_in.sort_by(|a, b| a.0.cmp(b.0));
        for (p, n) in rel_in {
            let m = self.places.main_project(p); // a worktree counts for its main project
            match rel.iter_mut().find(|(k, _)| *k == m) {
                Some(x) => x.1 += n,
                None => rel.push((m, *n)),
            }
        }
        let mut waiting: Option<String> = None;
        for e in &pend {
            for w in &e.wait {
                if let Some(j) = resolve_wait(w, jobs) {
                    waiting = Some(j);
                }
            }
        }
        // every live job this session is blocked on: its foreground wait, plus running background shells that wait
        let mut waits_on: Vec<String> = vec![];
        let push = |x: String, v: &mut Vec<String>| {
            if !v.contains(&x) {
                v.push(x);
            }
        };
        if let Some(w) = &waiting {
            push(w.clone(), &mut waits_on);
        }
        for h in helpers.iter().filter(|h| h["kind"] == "shell" && h["state"] == "running") {
            for w in h["waits"].as_array().into_iter().flatten().filter_map(Value::as_str) { // fallback: a hook record with no waits list has no waits
                push(w.to_string(), &mut waits_on);
            }
        }
        for w in g.proc_waits.get(&s.id).into_iter().flatten() { // fallback: a session with no process waits has none
            if let Some(j) = resolve_wait(w, jobs) {
                push(j, &mut waits_on);
            }
        }
        // still waiting, but for what is not known: not idle either
        let waiting_bg = waits_on.is_empty() && Self::live_shells(s, now).iter().any(|sh| wait_unnamed(sh.desc.as_deref().unwrap_or(""), sh.inp.get("command").and_then(Value::as_str).unwrap_or(""))); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
        let (hook, ct) = {
            let mut m = self.meta.lock().expect("meta lock");
            let mut h = m.hooks.get(&s.id).map(|h| (h.t, h.msg.clone()));
            if let Some((ht, _)) = h {
                if s.last_act_t > ht + 0.5 || num(r.get("statusUpdatedAt")) / 1000.0 > ht + 0.5 {
                    m.hooks.remove(&s.id); // the session has moved on
                    h = None;
                }
            }
            // compacting: from its PreCompact hook until the compact_boundary lands (or it gives up: idle, or 15 min)
            let mut ct = m.compacting.get(&s.id).copied();
            if let Some(c) = ct {
                if s.compactions.iter().any(|t| *t >= c - 2.0) || now - c > 900.0 || (idle && now - c > 30.0) {
                    m.compacting.remove(&s.id);
                    ct = None;
                }
            }
            (h, ct)
        };
        let st_t = r.get("statusUpdatedAt").filter(|v| truthy(Some(v))).or_else(|| r.get("updatedAt").filter(|v| truthy(Some(v)))).and_then(Value::as_f64).unwrap_or(now * 1000.0) / 1000.0; // fallback: a registry entry with no status time is dated now, as Python
        let wj = waiting.as_ref().and_then(|w| jobs.iter().find(|j| j["id"] == *w));
        let mut doing: Option<String> = None;
        if wj.is_some() && !pend.is_empty() {
            doing = Some(format!("Waiting on {}", nice_job(wj.and_then(|j| j.get("name")).and_then(Value::as_str))));
        } else if let Some(e) = ae {
            let mut d = step_phrase(&e.tool, e.inp.as_ref().unwrap_or(&Value::Null), jobs, pend.iter().any(|p| p.id == e.id)); // fallback: an event with no kept input (a subagent's) has none; the phrase reads null as empty input
            if e.tool == "Read" {
                // several reads in a row
                // an event that fell out of the 800 kept has no place in the row of reads: its own phrase stands
                if let Some(at) = tools.iter().rposition(|x| x.id == e.id) {
                    let mut i = at as isize;
                    let mut files: HashSet<String> = HashSet::new();
                    while i >= 0 && tools[i as usize].tool == "Read" {
                        let t = tools[i as usize];
                        files.insert(t.inp.as_ref().and_then(|x| x.get("file_path")).and_then(Value::as_str).filter(|f| !f.is_empty()).map_or(t.arg.clone(), String::from)); // fallback: a Read with no file path shows its argument text
                        i -= 1;
                    }
                    if files.len() > 1 {
                        d = format!("Reading {} files", files.len());
                    }
                }
            }
            doing = Some(d);
        }
        let top = self.placed(&s.id, &name, s_of(&r, "cwd"), &s.edits, homes, roster);
        let born = num(r.get("startedAt")) / 1000.0; // a question from before this process started belongs to an earlier run
        let mut asks: Vec<Value> = s.pending.iter().filter(|(_, e)| e.ask.is_some() && e.t >= born - 5.0).map(|(k, e)| json!({"id": k, "t": e.t, "questions": e.ask})).collect();
        asks.sort_by(|a, b| num(a.get("t")).total_cmp(&num(b.get("t"))));
        let jp = wj.map(|wj| {
            let pr = wj.get("progress").filter(|p| truthy(Some(p))).cloned().unwrap_or_else(|| json!({})); // fallback: a job with no progress record has none, as Python's `progress or {}`
            json!({"name": nice_job(wj.get("name").and_then(Value::as_str)),
                   "pct": pr.get("frac").and_then(Value::as_f64).map(|f| (f * 100.0).round_ties_even() as i64), "eta_s": pr.get("left").cloned().unwrap_or(Value::Null)}) // fallback: Python does the same: no ETA shows null
        });
        let jobs_of: Vec<Value> = by.get(&name).map(|v| v.iter().take(12).map(|j| {
            let fk = fail_kind(j["state"].as_str().unwrap_or(""), j.get("note").and_then(Value::as_str), j.get("exit"), j.get("cmd").and_then(Value::as_str), j.get("check") == Some(&Value::Bool(true))); // fallback: a job record with no state is not failed
            json!({"id": j["id"], "state": j["state"], "label": nice_job(j.get("name").and_then(Value::as_str)), "started": j.get("started"), "ended": j.get("ended"), "fail_kind": fk})
        }).collect()).unwrap_or_default(); // fallback: an agent with no jobs lists none, as Python's `by.get(name, [])`
        let model = s.model.clone();
        let limit = Self::limit(g, model.as_deref());
        let ctx_auto = Self::window(g, model.as_deref()).is_some_and(|w| w == "auto");
        let needs_msg = hook.as_ref().map(|h| h.1.clone());
        let n_open: usize = asks.iter().map(|a| a["questions"].as_array().map_or(0, Vec::len)).sum(); // fallback: a question block with no questions list counts as none
        // fallback: a session no correspondence.md heading names has no home projects
        let home: Vec<Value> = homes.get(&s.id).into_iter().flatten().map(|p| self.places.proj_entry(p, &[])).collect();
        let summary = if s.summary.is_empty() { plain_summary(s.last_text.as_deref().unwrap_or(""), 140) } else { s.summary.clone() }; // fallback: a session with no text yet has no summary
        let compactions = {
            let mut c = s.compactions.clone();
            c.sort_by(f64::total_cmp);
            c
        };
        let open_url = r.get("bridgeSessionId").filter(|b| truthy(Some(b))).map(|b| format!("https://claude.ai/code/{}", b.as_str().map_or_else(|| b.to_string(), String::from))); // fallback: a link id that is not text shows in its JSON form
        let needs_plain = match &hook {
            Some(h) => json!(plain_needs(&h.1)),
            None if !asks.is_empty() => json!("Asked you a question"),
            None => Value::Null,
        };
        let mut o = Map::new();
        let mut put = |k: &str, v: Value| {
            o.insert(k.to_string(), v);
        };
        put("id", json!(s.id));
        put("name", json!(name));
        put("host", json!(s.host));
        put("entrypoint", json!(r.get("entrypoint")));
        put("pid", json!(r.get("pid")));
        put("cwd", json!(r.get("cwd")));
        put("status", json!(status));
        put("waiting_for", json!(r.get("waitingFor")));
        put("status_since", json!(((now - st_t).round_ties_even() as i64).max(0)));
        put("status_t", json!(st_t));
        if r.get("turn_failed") == Some(&Value::Bool(true)) {
            put("turn_failed", json!(true)); // a local agent's last model call failed (`job agent` writes it)
        }
        put("started", json!((num(r.get("startedAt")) / 1000.0).round_ties_even() as i64));
        put("open_url", json!(open_url));
        put("model", json!(model));
        put("ctx", json!(s.ctx));
        put("ctx_limit", json!(limit));
        put("ctx_auto", json!(ctx_auto));
        put("ctx_hist", Value::Array(s.hist.iter().map(|(t, c)| json!([t, c])).collect()));
        put("compactions", json!(compactions));
        put("replace", json!(compact_flag(s.compactions.len())));
        put("cache_expires", json!(s.last_asst_t.map(|t| (t + if s.wrote_1h { 3600.0 } else { 300.0 }).round_ties_even() as i64)));
        put("activity", act);
        put("recent", json!(recent));
        put("last_text", json!(s.last_text));
        let errs: Vec<&str> = s.read_error.iter().map(String::as_str).chain(s.sub_errors.values().map(String::as_str)).collect();
        if !errs.is_empty() {
            put("error", json!(errs.join("; "))); // a transcript that cannot be read leaves the row's text and numbers short: say so
        }
        put("projects", Value::Array(counter_top(pc, 6).into_iter().map(|(p, n)| json!({"name": p, "n": n})).collect()));
        put("rel", Value::Array(counter_top(rel, 6).into_iter().map(|(p, n)| self.places.proj_entry(&p, &[("n", json!(n))])).collect()));
        put("home", json!(home));
        put("edits", Value::Object(edits));
        put("models", json!(s.models));
        put("subagents", json!({"n": s.n_subs + s.sc_ids.len(), "active": s.sub_active, "models": s.sub_models}));
        put("helpers", json!(helpers));
        put("shots", Value::Array(s.shots.iter().map(|o| json!({"id": o.id, "t": o.t, "tool": o.tool})).collect()));
        put("jobs", json!(jobs_of));
        put("git_t", json!(git_t));
        put("user_t", json!(s.user_t));
        put("waiting_job", json!(waiting));
        put("waits_on", json!(waits_on));
        put("waiting_bg", json!(waiting_bg));
        put("needs_you", json!(hook.is_some() || !asks.is_empty()));
        put("compacting", json!(ct.is_some()));
        put("needs_msg", json!(needs_msg));
        put("needs_plain", needs_plain);
        put("asks", json!(asks));
        put("open_questions", json!(n_open));
        put("doing", json!(doing));
        put("asked", json!(s.asked));
        if let Some(from) = &s.asked_from {
            put("asked_from", json!(from));
        }
        put("project_label", json!(self.places.project_label(top.as_deref())));
        put("summary", json!(summary));
        put("job_progress", json!(jp));
        Value::Object(o)
    }

    /// The project a session sits under, decided here only, in this order of trust:
    /// 1. a `correspondence.md` heading with its `<!-- session: ID -->` line (several: the one it edited most, else the first by name);
    /// 2. its roster row: the one project folder its rows name first in backticks;
    /// 3. its start folder, when inside a project (a worktree counts for its main project);
    /// 4. the project whose files it edited (Edit and Write tools, notes left out): most files, then the latest edit. A path that
    ///    was only read or named in a command never counts.
    ///
    /// Else the name of a start folder outside the project folders, as Python. The page takes a live job's project only when this is
    /// None. Python instead took the job's, then the project most named by the calls of the last 30 minutes, reads included.
    fn placed(&self, sid: &str, name: &str, cwd: &str, edits: &HashMap<String, f64>, homes: &HashMap<String, Vec<String>>, roster: &[RosterProject]) -> Option<String> {
        let mut edited: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
        for (path, t) in edits {
            // a worktree kept under `.claude/worktrees` is work, not a note
            if is_note(&path.replace("/.claude/worktrees/", "/worktrees/")) {
                continue;
            }
            if let Some(p) = self.places.project_of(path) {
                let e = edited.entry(p).or_insert((0, 0.0));
                *e = (e.0 + 1, e.1.max(*t));
            }
        }
        let n_of = |p: &str| edited.get(&self.places.main_project(p)).map_or(0, |e| e.0); // fallback: a project with no edited file counts none
        let heading = homes.get(sid).and_then(|h| h.iter().rev().max_by_key(|p| n_of(p)).cloned());
        heading
            .or_else(|| roster_project(roster, name))
            .or_else(|| self.places.project_of(cwd))
            .or_else(|| edited.iter().max_by(|a, b| a.1 .0.cmp(&b.1 .0).then(a.1 .1.total_cmp(&b.1 .1)).then(b.0.cmp(a.0))).map(|(p, _)| p.clone()))
            .or_else(|| top_from_cwd(cwd).filter(|_| !self.places.under_project_bases(cwd)))
    }

    /// Each roster row's title and the first project folder it names, read again after 15 s.
    fn roster(&self, g: &mut Inner) -> Vec<RosterProject> {
        if let Some((t, v)) = &g.roster {
            if t.elapsed().as_secs_f64() < 15.0 {
                return v.clone();
            }
        }
        let text = match std::fs::read_to_string(&self.places.roster) {
            Ok(t) => t,
            Err(e) => {
                // a machine with no roster has none; any other failure is said
                if e.kind() != std::io::ErrorKind::NotFound {
                    fallback::used_once(&self.places.roster.display().to_string(), "roster", e, "no roster rows: sessions are placed without them");
                }
                String::new()
            }
        };
        let rows: Vec<RosterProject> = super::who::parse_roster(&text).into_iter().filter_map(|r| {
            let project = r.ticked.iter().find_map(|t| {
                if t.contains(['/', '\\']) {
                    return self.places.project_of(t);
                }
                [(self.places.code.join(t), t.clone()), (self.places.opt.join(t), format!("opt/{t}"))].into_iter().find(|(d, _)| !t.starts_with('.') && d.is_dir()).map(|x| x.1)
            })?;
            Some((r.title, project))
        }).collect();
        g.roster = Some((std::time::Instant::now(), rows.clone()));
        rows
    }

    fn collisions(&self, recs: &[Value], now: f64) -> Vec<Value> {
        let mut by: std::collections::BTreeMap<String, std::collections::BTreeMap<String, std::collections::BTreeSet<String>>> = Default::default();
        for r in recs {
            let Some(edits) = r["edits"].as_object() else { continue };
            for (p, t) in edits {
                if t.as_f64().unwrap_or(0.0) >= now - 1800.0 { // fallback: an edit with no time is not recent
                    if let Some(pj) = self.places.projects_in(p).first() {
                        by.entry(pj.clone()).or_default().entry(r["name"].as_str().unwrap_or("").to_string()).or_default().insert(p.clone()); // fallback: an agent with no name groups under the empty name, as Python
                    }
                }
            }
        }
        let mut out = vec![];
        for (proj, agents) in by {
            if agents.len() < 2 {
                continue;
            }
            let all: std::collections::BTreeSet<&String> = agents.values().flatten().collect(); // fallback: each agent's file set is joined into one set, so no file is dropped
            let files: Vec<&String> = all.into_iter().filter(|f| agents.values().filter(|s| s.contains(*f)).count() > 1).take(20).collect();
            out.push(json!({"project": proj, "label": self.places.project_label(Some(&proj)), "agents": agents.keys().collect::<Vec<_>>(), "files": files}));
        }
        out
    }

    // ---- the desktop app's own list of sessions

    fn desk_scan(&self, g: &mut Inner, now: f64) {
        let Some(root) = self.places.desktop_sessions.clone() else { return };
        if now - g.desk_t < DESK_SCAN_S {
            return;
        }
        g.desk_t = now;
        let mut files: Vec<PathBuf> = vec![];
        if let Ok(a) = std::fs::read_dir(&root) { // fallback: a Desktop sessions folder that is not there has no sessions
            for d1 in a.flatten() { // fallback: a folder entry that cannot be read is left out
                if let Ok(b) = std::fs::read_dir(d1.path()) { // fallback: a folder that cannot be read has no sessions
                    for d2 in b.flatten() { // fallback: a folder entry that cannot be read is left out
                        if let Ok(c) = std::fs::read_dir(d2.path()) { // fallback: a folder that cannot be read has no sessions
                            files.extend(c.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| { let n = n.to_string_lossy(); n.starts_with("local_") && n.ends_with(".json") }))); // fallback: a folder entry that cannot be read is left out
                        }
                    }
                }
            }
        }
        files.sort();
        let seen: HashSet<PathBuf> = files.iter().cloned().collect();
        for f in files {
            let Some(m) = mtime_ns(&f) else { continue };
            if g.desk.iter().any(|(p, e)| *p == f && e.0 == m) {
                continue;
            }
            let parsed = std::fs::read_to_string(&f).map_err(|e| format!("cannot read: {e}")).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| format!("not valid JSON: {e}")));
            let info = match parsed {
                Ok(d) => {
                    g.bad_desk.remove(&f);
                    desk_info(&d)
                }
                // no session from this file, and a row that names the file and why (Python left it out without a word)
                Err(why) => {
                    g.bad_desk.insert(f.clone(), why);
                    None
                }
            };
            match g.desk.iter_mut().find(|(p, _)| *p == f) {
                Some(slot) => slot.1 = (m, info),
                None => g.desk.push((f, (m, info))),
            }
        }
        g.desk.retain(|(p, _)| seen.contains(p));
        g.bad_desk.retain(|p, _| seen.contains(p));
    }

    /// One agent row for each session file that could not be read: named with its path and cause, no session behind it.
    fn bad_rows(&self, g: &Inner, now: f64) -> Vec<Value> {
        let all = g.bad_reg.iter().map(|(h, p, why)| (h.as_str(), p, why)).chain(g.bad_desk.iter().map(|(p, why)| ("win", p, why)));
        all.map(|(host, p, why)| {
            let name = p.file_name().expect("a session file has a name").to_string_lossy().into_owned();
            let mut r = self.blank_row(&format!("unreadable:{}", p.display()), &name, host, "", now);
            r["error"] = json!(format!("{}: {why}", p.display()));
            r["status"] = json!("error");
            r
        })
        .collect()
    }

    /// An agent record with every field present and nothing in it: the shape the page reads.
    fn blank_row(&self, id: &str, name: &str, host: &str, cwd: &str, now: f64) -> Value {
        let mut r = json!({"id": id, "name": name, "host": host, "entrypoint": null, "pid": null, "cwd": cwd, "status": "idle", "waiting_for": null,
            "status_since": 0, "status_t": now, "started": 0, "open_url": null, "model": null,
            "ctx": null, "ctx_limit": null, "ctx_hist": [], "compactions": [], "replace": "", "cache_expires": null, "activity": null, "recent": [], "last_text": null});
        let rest = json!({"projects": [], "rel": [], "home": [], "edits": {}, "models": {}, "subagents": {"n": 0, "active": 0, "models": {}}, "helpers": [], "jobs": [], "waiting_job": null,
            "waits_on": [], "needs_you": false, "compacting": false, "needs_msg": null, "needs_plain": null, "asks": [], "open_questions": 0, "doing": null, "asked": null});
        let tail = json!({"project_label": null, "summary": null, "job_progress": null, "closed": true});
        for part in [rest, tail] {
            r.as_object_mut().expect("an object").extend(part.as_object().expect("an object").clone());
        }
        r
    }

    fn desk_records(&self, g: &Inner, now: f64, homes: &HashMap<String, Vec<String>>, roster: &[RosterProject]) -> Vec<Value> {
        let mut out = vec![];
        for (_, info) in g.desk.iter().map(|(_, e)| e) {
            let Some(i) = info.as_ref().filter(|i| !i.archived) else { continue };
            if g.sess.contains(&i.id) || g.gone.contains(&i.id) || g.replaced.contains(&i.id) || g.repl.contains(&i.id) {
                continue;
            }
            let name = self.name_of(g, &i.id, &json!({"name": i.name, "cwd": i.cwd}));
            let top = self.placed(&i.id, &name, &i.cwd, &Default::default(), homes, roster);
            let mut r = json!({"id": i.id, "name": name, "host": "win", "entrypoint": "claude-desktop", "pid": null, "cwd": i.cwd, "status": "idle", "waiting_for": null,
                "status_since": ((now - i.t).round_ties_even() as i64).max(0), "status_t": i.t, "started": i.started.round_ties_even() as i64, "open_url": null, "model": i.model,
                "ctx": null, "ctx_limit": null, "ctx_hist": [], "compactions": [], "replace": "", "cache_expires": null, "activity": null, "recent": [], "last_text": null});
            let rest = json!({"projects": [], "rel": [], "home": [], "edits": {}, "models": {}, "subagents": {"n": 0, "active": 0, "models": {}}, "helpers": [], "jobs": [], "waiting_job": null,
                "waits_on": [], "needs_you": false, "compacting": false, "needs_msg": null, "needs_plain": null, "asks": [], "open_questions": 0, "doing": null, "asked": null});
            let tail = json!({"project_label": self.places.project_label(top.as_deref()), "summary": i.summary, "job_progress": null, "closed": true});
            for part in [rest, tail] {
                r.as_object_mut().expect("an object").extend(part.as_object().expect("an object").clone());
            }
            out.push(r);
        }
        out
    }

    /// The id that replaced record `r`: the same process under a new session id (`/clear` keeps the process, so the pid and
    /// startedAt of its registry entry). Sessions of different processes are never one another's, however alike their folder
    /// and start time. A record that has ended keeps its process as `ended_pid`.
    fn replaced_by(g: &Inner, r: &Value) -> Option<String> {
        let st = r.get("started").and_then(Value::as_i64).filter(|s| *s != 0)?;
        let pid = r.get("pid").and_then(Value::as_u64).or_else(|| r.get("ended_pid").and_then(Value::as_u64))?;
        let m: Vec<&String> = g.reg.iter().filter(|(sid, (h, d))| {
            *sid != r["id"].as_str().unwrap_or("") && Some(h.as_str()) == r.get("host").and_then(Value::as_str) && d.get("pid").and_then(Value::as_u64) == Some(pid) && (num(d.get("startedAt")) / 1000.0).round_ties_even() as i64 == st // fallback: a record with no id matches no session
        }).map(|(sid, _)| sid).collect();
        if m.len() == 1 { Some(m[0].clone()) } else { None }
    }

    fn note_replaced(&self, g: &mut Inner, old: &str, new: &str) {
        if old == new || g.repl.get(old).is_some_and(|x| x == new) {
            return;
        }
        let mut cur = new.to_string();
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(n) = g.repl.get(&cur) {
            if !seen.insert(cur.clone()) {
                break;
            }
            cur = n.clone(); // new already leads back to old: that would be a cycle
        }
        if cur == old {
            return;
        }
        g.repl.remove(old);
        g.repl.insert(old.to_string(), new.to_string());
        self.save_repl(g, &[]);
    }

    /// Write the old -> new map, merged with what is in the file (a one-off `job top` may write it too), under `agents_replaced.lock`.
    fn save_repl(&self, g: &mut Inner, drop: &[String]) {
        if crate::core::state::is_shadow() {
            return; // the preview changes nothing: what it learns stays in memory
        }
        let lock = FileLock::acquire(&self.state.dir().join("agents_replaced.lock"));
        let Ok(_lock) = lock else { // fallback: a lock that cannot be taken is named on stderr and the save is skipped
            eprintln!("agents: replaced ids: cannot lock agents_replaced.lock");
            return;
        };
        let text = std::fs::read_to_string(self.repl_path()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()); // fallback: Python does the same: a missing or damaged file merges as empty
        let mut cur = read_repl(&text);
        for k in drop {
            cur.remove(k);
        }
        for (k, v) in g.repl.iter() {
            if cur.get(k) != Some(v) {
                cur.remove(k);
                cur.insert(k.clone(), v.clone());
            }
        }
        cur.cap(REPL_MAX);
        let obj: Map<String, Value> = cur.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        match write_atomic(&self.repl_path(), serde_json::to_string_pretty(&Value::Object(obj)).expect("JSON serialises").as_bytes(), Mode::Secret) {
            Ok(()) => g.repl = cur,
            Err(e) => eprintln!("agents: replaced ids: {e}"),
        }
    }

    fn save_gone(&self, g: &Inner) {
        if crate::core::state::is_shadow() {
            return; // the preview changes nothing: what it learns stays in memory
        }
        let obj: Map<String, Value> = g.gone.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if let Err(e) = write_atomic(&self.gone_path(), serde_json::to_string(&Value::Object(obj)).expect("JSON serialises").as_bytes(), Mode::Default) {
            eprintln!("agents: gone sessions: {e}");
        }
    }

    /// When the local agent `sid` ended: its last sign of life; `else_t` for one that records none.
    fn ended_at(&self, sid: &str, else_t: f64) -> f64 {
        match super::provider::last_sign(&super::provider::local_home(self.state.dir()), sid) {
            Ok(t) => t.unwrap_or(else_t), // fallback: an agent from before signs were written
            Err(e) => {
                crate::core::fallback::used("sign of life", e.to_string(), "the time the agent was found gone or last changed");
                else_t
            }
        }
    }

    /// The record of a session that ended. A local agent's also says whether it `stopped`: gone without ending on purpose.
    fn close(&self, rec: Value, t: f64) -> Value {
        let (pid, mid_turn) = (rec["pid"].clone(), rec["status"] != "idle");
        let mut r = closed_record(rec, t);
        r["ended_pid"] = pid;
        if r["entrypoint"] == "local-agent" {
            let sid = r["id"].as_str().unwrap_or("").to_string(); // fallback: a record with no id has no mark
            match super::provider::ended_on_purpose(&super::provider::local_home(self.state.dir()), &sid) {
                Ok(on_purpose) => {
                    r["stopped"] = json!(!on_purpose || r["turn_failed"] == true);
                    if !on_purpose && mid_turn {
                        r["summary"] = Value::Null; // its last words announced the work it was stopped in: no result
                    }
                }
                Err(e) => r["error"] = json!(e.to_string()),
            }
        }
        r
    }

    /// The next call reads the sessions afresh: something about them is known to have changed.
    pub fn mark_dirty(&self) {
        self.meta.lock().expect("meta lock").dirty = true;
    }

    fn delivery_ids(&self, g: &mut Inner) -> HashSet<String> {
        let p = self.state.dir().join("delivery_runs.json");
        let Some(m) = mtime_ns(&p) else { return HashSet::new() };
        if g.delivery.0 != m {
            let ids: HashSet<String> = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().filter_map(|x| x.as_str().map(String::from)).collect(); // fallback: Python does the same: a damaged file lists no delivery runs
            g.delivery = (m, ids);
        }
        g.delivery.1.clone()
    }

    fn phase2(&self, g: &mut Inner, jobs: &[Value], now: f64, mono: f64) {
        let mut changed = false;
        let live_ids: HashSet<String> = g.reg.iter().map(|(k, _)| k.clone()).collect();
        g.replaced.retain(|k| live_ids.contains(k));
        let back: Vec<String> = g.repl.iter().filter(|(k, _)| live_ids.contains(k)).map(|(k, _)| k.clone()).collect(); // an old id that is live again (resumed): use it directly
        for k in &back {
            g.repl.remove(k);
        }
        if !back.is_empty() {
            self.save_repl(g, &back);
        }
        let gone_ids: Vec<String> = g.sess.iter().filter(|(k, _)| !live_ids.contains(k)).map(|(k, _)| k.clone()).collect();
        for sid in gone_ids {
            // an ended local agent is read whole from its files below: the last look may have missed its last words
            if g.dead_local.iter().any(|d| d.0 == sid) {
                g.sess.remove(&sid);
                continue;
            }
            let r = g.out.as_ref().and_then(|o| o.0.iter().find(|x| x["id"] == sid.as_str()).cloned());
            let nid = r.as_ref().and_then(|r| Self::replaced_by(g, r));
            if let Some(nid) = nid {
                self.note_replaced(g, &sid, &nid); // before the record goes
                g.replaced.insert(sid.clone());
            } else if let Some(r) = r {
                // keep it on the list as an idle session (it went idle when its process ended, if not before). A local agent
                // counts from when it ended: it stays on the Map that long, however long it had been idle
                let t = if r["entrypoint"] == "local-agent" { self.ended_at(&sid, now) } else if r["status"] == "idle" { num(r.get("status_t")) } else { now };
                g.gone.insert(sid.clone(), self.close(r, t));
                changed = true;
            }
            g.sess.remove(&sid);
        }
        let arch: HashSet<String> = g.desk.iter().filter_map(|(_, e)| e.1.as_ref()).filter(|i| i.archived).flat_map(|i| i.ids.clone()).collect();
        let gids: Vec<String> = g.gone.iter().map(|(k, _)| k.clone()).collect();
        for sid in gids {
            let nid = if live_ids.contains(&sid) { None } else { g.gone.get(&sid).and_then(|r| Self::replaced_by(g, r)) };
            let age = now - num(g.gone.get(&sid).and_then(|r| r.get("status_t")));
            if live_ids.contains(&sid) || age > GONE_KEEP_S || nid.is_some() || arch.contains(&sid) {
                if let Some(nid) = nid {
                    self.note_replaced(g, &sid, &nid); // saved before the removal below is
                    g.replaced.insert(sid.clone());
                }
                g.gone.remove(&sid);
                changed = true;
            }
        }
        if changed {
            self.save_gone(g);
        }
        let live: Vec<(String, (String, Value))> = g.reg.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let changed_ids = g.changed.clone();
        for (sid, (host, d)) in live {
            if !g.sess.contains(&sid) {
                g.sess.insert(sid.clone(), Sess::new(&sid));
            }
            let s = g.sess.get_mut(&sid).expect("just inserted");
            s.reg = d;
            s.host = host;
            // one bad transcript must not hide the other agents: a read error is printed inside `follow`
            let mut taken = std::mem::replace(s, Sess::new(&sid));
            self.follow(&mut taken, mono, &changed_ids);
            *g.sess.get_mut(&sid).expect("still there") = taken;
        }
        let mut by: HashMap<String, Vec<Value>> = HashMap::new();
        let mut by_order: Vec<String> = vec![];
        for j in jobs {
            if let Some(b) = j.get("by").and_then(Value::as_str).filter(|b| !b.is_empty()) {
                if !by.contains_key(b) {
                    by_order.push(b.to_string());
                }
                by.entry(b.to_string()).or_default().push(j.clone());
            }
        }
        self.desk_scan(g, now);
        let sname: Vec<(String, String)> = g.sess.iter().map(|(id, s)| (id.clone(), self.name_of(g, id, &s.reg))).collect();
        let names: HashSet<String> = sname.iter().map(|x| x.1.clone()).collect();
        for k in by_order.iter().filter(|k| !names.contains(*k)) {
            // a session renamed since it started the job still owns it, and so does one that waits on such jobs
            let n = super::owners::by_owner(k, &names).or_else(|| super::owners::learned_owner(&g.by_seen, k, &sname.iter().map(|x| x.0.clone()).collect::<Vec<_>>()).and_then(|id| sname.iter().find(|x| x.0 == id).map(|x| x.1.clone())));
            if let Some(n) = n {
                let moved = by.remove(k).unwrap_or_default(); // fallback: a job name that vanished while moving has no jobs to move
                by.entry(n).or_default().extend(moved);
            }
        }
        for js in by.values_mut() {
            js.sort_by_key(|j| !is_live(j)); // a record lists only its first 12: live jobs must be among them
        }
        self.scan_waits(g, now);
        let homes = self.homes(g);
        let roster = self.roster(g);
        let ids: Vec<String> = g.sess.iter().map(|(k, _)| k.clone()).collect();
        let mut recs = vec![];
        for id in ids {
            let mut s = std::mem::replace(g.sess.get_mut(&id).expect("listed"), Sess::new(&id));
            let helpers = self.helpers(&mut s, now, jobs);
            let rec = self.record(g, &mut s, now, jobs, &by, helpers, &homes, &roster);
            *g.sess.get_mut(&id).expect("still there") = s;
            recs.push(rec);
        }
        let waits: HashMap<String, Vec<String>> = recs.iter().map(|r| (r["id"].as_str().unwrap_or("").to_string(), r["waits_on"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect())).collect(); // fallback: a record with no id owns no waits
        if super::owners::learn_owners(&mut g.by_seen, &waits, jobs, &names) {
            self.save_owners(g);
        }
        // a local agent that died while no dashboard watched (a restart of the PC): its files still say who it was
        let mut found = false;
        for (sid, host, d) in std::mem::take(&mut g.dead_local) {
            if g.sess.contains(&sid) || g.gone.contains(&sid) || g.replaced.contains(&sid) {
                continue;
            }
            let t = self.ended_at(&sid, num(d.get("statusUpdatedAt")) / 1000.0);
            if now - t > GONE_KEEP_S {
                continue;
            }
            let mut s = Sess::new(&sid);
            s.reg = d;
            s.host = host;
            self.follow(&mut s, mono, &changed_ids);
            let rec = self.record(g, &mut s, now, jobs, &by, vec![], &homes, &roster);
            g.gone.insert(sid, self.close(rec, t));
            found = true;
        }
        if found {
            self.save_gone(g);
        }
        let mut all = recs.clone();
        for (id, gr) in g.gone.iter() {
            let mut r = gr.clone();
            r.as_object_mut().expect("a record is an object").remove("ended_pid");
            r["name"] = json!(self.name_of(g, id, &r)); // a session renamed after it ended
            all.push(r);
        }
        all.extend(self.desk_records(g, now, &homes, &roster));
        all.extend(self.bad_rows(g, now));
        let own = self.delivery_ids(g);
        if !own.is_empty() {
            all.retain(|r| !own.contains(r["id"].as_str().unwrap_or(""))); // the dashboard's own delivery runs are not agents // fallback: a record with no id is not a delivery run
        }
        let coll = self.collisions(&recs, now);
        // a sender known only by its id is shown by that session's name
        let named: Vec<Option<String>> = all.iter().map(|r| r["asked_from"].as_str().map(|f| super::provider::sender_name(f, &all))).collect();
        for (r, name) in all.iter_mut().zip(named) {
            if let Some(name) = name {
                r["asked_from"] = json!(name);
            }
        }
        // a local agent that has stopped giving signs of life says so wherever its state is shown
        let home = super::provider::local_home(self.state.dir());
        for r in all.iter_mut().filter(|r| r["entrypoint"] == "local-agent" && r["closed"] != true) {
            let sid = r["id"].as_str().unwrap_or(""); // fallback: a record with no id has no sign file
            match super::provider::last_sign(&home, sid) {
                Ok(t) => {
                    if t.is_some_and(|t| now - t > super::provider::SILENT_S) {
                        r["silent"] = json!(true);
                    }
                }
                Err(e) => r["error"] = json!(e.to_string()),
            }
        }
        g.out = Some((all, coll));
        self.meta.lock().expect("meta lock").known = g.sess.iter().map(|(k, _)| k.clone()).collect();
        g.repl_pub = Self::resolve_repl(g);
    }

    fn save_owners(&self, g: &Inner) {
        if crate::core::state::is_shadow() {
            return; // the preview changes nothing: what it learns stays in memory
        }
        let obj: Map<String, Value> = g.by_seen.iter().map(|(by, d)| (by.clone(), Value::Object(d.iter().map(|(s, v)| (s.clone(), json!(v))).collect()))).collect();
        if let Err(e) = write_atomic(&self.owners_path(), serde_json::to_string_pretty(&Value::Object(obj)).expect("JSON serialises").as_bytes(), Mode::Secret) {
            eprintln!("agents: job owners: {e}");
        }
    }

    /// `{session id: [project key]}`: the projects whose correspondence.md has a heading owned by that session, rescanned every 15 s.
    fn homes(&self, g: &mut Inner) -> HashMap<String, Vec<String>> {
        if let Some((t, m)) = &g.homes {
            if t.elapsed() < std::time::Duration::from_secs(15) {
                return m.clone();
            }
        }
        let m = super::docs::session_homes(&self.places);
        g.homes = Some((std::time::Instant::now(), m.clone()));
        m
    }

    /// old id -> newest id, following chains (A -> B -> C); cycles and ids that are live themselves are left out.
    fn resolve_repl(g: &Inner) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (k, v) in g.repl.iter() {
            let (mut cur, mut seen, mut ok) = (v.clone(), HashSet::from([k.clone()]), true);
            while g.repl.contains(&cur) && !g.reg.contains(&cur) {
                if seen.contains(&cur) {
                    ok = false;
                    break;
                }
                seen.insert(cur.clone());
                cur = g.repl.get(&cur).expect("checked").clone();
            }
            if ok && cur != *k && !g.reg.contains(k) {
                out.insert(k.clone(), cur);
            }
        }
        out
    }

    /// The agents list and the edit collisions. A refresh runs at most every `AG_SCAN_S`; the calls in between return the cached
    /// records with a current `status_since`.
    pub fn scan(&self, jobs: &[Value], now: f64) -> (Vec<Value>, Vec<Value>) {
        let t0 = std::time::Instant::now();
        let mono = mono_now();
        let mut g = self.inner.lock().expect("agents lock");
        let first = g.out.is_none();
        let dirty = std::mem::take(&mut self.meta.lock().expect("meta lock").dirty);
        let mut worked = true;
        if first || dirty || now - g.last_scan >= AG_SCAN_S {
            g.last_scan = now;
            self.kick_tasklist(first);
            self.load_settings(&mut g, mono);
            let reg = self.registry(&mut g);
            g.reg = reg;
            self.phase2(&mut g, jobs, now, mono);
        } else {
            worked = false;
        }
        let (recs, coll) = g.out.clone().expect("a scan has run");
        let res: Vec<Value> = recs.into_iter().map(|mut r| {
            let t = num(r.get("status_t"));
            r["status_since"] = json!(((now - t).round_ties_even() as i64).max(0));
            r
        }).collect();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        // Python leaves the start-up scan (a whole-file read) out of the averages; here it counts too, so the block never holds a null
        // for a server that has scanned once (deliberate difference, listed in the report)
        if first {
            g.first_ms = Some(ms);
        }
        g.calls.0 += 1;
        g.calls.1 += ms;
        if worked {
            g.perf.push_back(ms);
            while g.perf.len() > 120 {
                g.perf.pop_front();
            }
        }
        (res, coll)
    }

    /// old session id -> the id that replaced it (`/clear`), for the status `replaced` block.
    pub fn replaced_map(&self) -> HashMap<String, String> {
        self.inner.lock().expect("agents lock").repl_pub.clone()
    }

    /// The job owners learned so far: `{by: {session id: [job ids]}}`.
    pub fn by_seen(&self) -> Ord<Ord<Vec<String>>> {
        self.inner.lock().expect("agents lock").by_seen.clone()
    }

    pub fn perf_stats(&self) -> Value {
        let g = self.inner.lock().expect("agents lock");
        let r = |x: f64, n: i32| (x * 10f64.powi(n)).round_ties_even() / 10f64.powi(n);
        let (n, tot) = g.calls;
        let perf: Vec<f64> = g.perf.iter().copied().collect();
        json!({"refresh_ms": if perf.is_empty() { Value::Null } else { json!(r(perf.iter().sum::<f64>() / perf.len() as f64, 2)) },
               "refresh_ms_max": if perf.is_empty() { Value::Null } else { json!(r(perf.iter().copied().fold(0.0, f64::max), 2)) },
               "call_ms_avg": if n == 0 { Value::Null } else { json!(r(tot / n as f64, 3)) }, "calls": n,
               "first_ms": g.first_ms.map(|x| x.round_ties_even() as i64)})
    }

    /// The main transcript of session `sid` (the voice connector's reply read, job.py `session_transcript`): the registered session's
    /// file, looked for now when the scan has not found it. The error names the cause.
    pub fn transcript_path(&self, sid: &str) -> Result<PathBuf, String> {
        let mut g = self.inner.lock().expect("agents lock");
        let s = g.sess.get_mut(sid).ok_or_else(|| "no such session is followed".to_string())?;
        if s.main.is_none() {
            s.next_find = 0.0;
            self.find(s, mono_now());
        }
        let found = s.main.as_ref().map(|f| f.path.clone());
        found.ok_or_else(|| "the session's transcript was not found".to_string())
    }

    /// One kept screenshot: `(media type, bytes)`.
    pub fn shot(&self, sid: &str, iid: &str) -> Option<(String, Vec<u8>)> {
        let g = self.inner.lock().expect("agents lock");
        let s = g.sess.get(sid)?;
        let o = s.shots.iter().find(|o| o.id == iid)?;
        match super::b64::decode(&o.b64) {
            Some(b) => Some((o.mt.clone(), b)),
            None => {
                eprintln!("agents: screenshot {iid} of {sid} is not valid base64");
                None
            }
        }
    }

    /// A Claude Code hook payload: Notification (the session needs the user) or PreCompact (it is compacting). True when the session is
    /// one the scan knows.
    pub fn hook(&self, p: &Value) -> bool {
        let Some(sid) = p.get("session_id").and_then(Value::as_str) else { return false };
        let known = || self.meta.lock().expect("meta lock").known.contains(sid);
        match p.get("hook_event_name").and_then(Value::as_str) {
            Some("PreCompact") => {
                let mut m = self.meta.lock().expect("meta lock");
                m.compacting.insert(sid.to_string(), crate::core::when::now());
                m.compacting.cap(200);
                m.dirty = true;
                drop(m);
                known()
            }
            Some("Notification") => {
                let msg: String = p.get("message").map(|m| m.as_str().map_or_else(|| m.to_string(), String::from)).filter(|m| m != "null").unwrap_or_default().chars().take(300).collect(); // fallback: a hook with no message has an empty one, as Python's `str(p.get('message') or '')`
                static W: OnceLock<Regex> = OnceLock::new();
                let waiting = W.get_or_init(|| Regex::new(r"(?i)waiting for your input").expect("fixed pattern"));
                if p.get("notification_type").and_then(Value::as_str) == Some("idle_prompt") || waiting.is_match(&msg) {
                    return known(); // Claude's alert a minute after any turn ends: not a need (a question shows in asks, an approval as its own alert)
                }
                let mut m = self.meta.lock().expect("meta lock");
                m.hooks.insert(sid.to_string(), Hook { t: crate::core::when::now(), msg: msg.clone() });
                m.hooks.cap(200);
                m.needs_q.push((sid.to_string(), msg));
                m.dirty = true;
                drop(m);
                known()
            }
            _ => false,
        }
    }

    /// The `(session id, message)` pairs of notifications not yet announced.
    pub fn take_needs(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.meta.lock().expect("meta lock").needs_q)
    }

    pub fn has_dirty(&self) -> bool {
        self.meta.lock().expect("meta lock").dirty
    }

    /// Count of unreadable state that was skipped (for the status).
    pub fn bad(&self) -> usize {
        self.inner.lock().expect("agents lock").bad
    }
}

fn mono_now() -> f64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() + 1.0
}

fn read_repl(v: &Option<Value>) -> Ord<String> {
    let mut out: Ord<String> = Ord::default();
    if let Some(Value::Object(m)) = v {
        for (k, x) in m {
            if let Some(s) = x.as_str() {
                if !k.is_empty() && !s.is_empty() && k != s {
                    out.insert(k.clone(), s.to_string());
                }
            }
        }
    }
    let n = out.len();
    if n > REPL_MAX {
        out.0.drain(..n - REPL_MAX);
    }
    out
}

/// A registry entry written by a non-interactive run (plan usage `claude -p`): never shown as an agent.
pub fn is_classifier_session(d: &Value) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let cwd = s_of(d, "cwd").replace('\\', "/").trim_end_matches('/').to_lowercase();
    if R.get_or_init(|| Regex::new(r"(^|/)appdata/local/workstation-qm$").expect("fixed pattern")).is_match(&cwd) {
        return true;
    }
    if let Some(k) = d.get("kind").filter(|k| !k.is_null()) {
        if k != "interactive" {
            return true;
        }
    }
    ["sdk-cli", "sdk-ts", "sdk-py", "print"].contains(&s_of(d, "entrypoint"))
}

fn desk_info(d: &Value) -> Option<Desk> {
    let cli = d.get("cliSessionId").filter(|v| truthy(Some(v))).or_else(|| d.get("lastAssistantCliSessionId").filter(|v| truthy(Some(v)))).and_then(Value::as_str)?.to_string();
    if truthy(d.get("isArchived")) {
        let ids = ["cliSessionId", "lastAssistantCliSessionId"].iter().filter_map(|k| d.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from)).collect();
        return Some(Desk { archived: true, ids, id: cli, title: None, name: String::new(), cwd: String::new(), t: 0.0, started: 0.0, model: None, summary: None });
    }
    let title = d.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(String::from);
    let cwd = s_of(d, "cwd").to_string();
    let name = d.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from).unwrap_or(if cwd_name(&cwd).is_empty() { cli.chars().take(8).collect() } else { cwd_name(&cwd) }); // fallback: Python does the same: no title shows the folder, then the id
    let ms = |k: &str| d.get(k).and_then(Value::as_f64).filter(|x| *x != 0.0);
    Some(Desk {
        archived: false,
        ids: vec![],
        id: cli,
        title,
        name,
        cwd,
        t: ms("lastActivityAt").or_else(|| ms("createdAt")).unwrap_or(0.0) / 1000.0, // fallback: Python does the same: no time reads as the epoch
        started: ms("createdAt").unwrap_or(0.0) / 1000.0, // fallback: Python does the same: no time reads as the epoch
        model: d.get("model").and_then(Value::as_str).map(String::from),
        summary: d.get("postTurnSummary").and_then(|p| p.get("status_detail")).and_then(Value::as_str).map(String::from),
    })
}
/// The record of a session whose process is gone: idle since `t`, asking and waiting for nothing.
fn closed_record(mut r: Value, t: f64) -> Value {
    let o = r.as_object_mut().expect("a record is an object");
    for (k, v) in [("status", json!("idle")), ("status_t", json!(t)), ("pid", Value::Null), ("closed", json!(true)), ("needs_you", json!(false)), ("needs_msg", Value::Null),
                   ("compacting", json!(false)), ("waiting_for", Value::Null), ("waiting_job", Value::Null), ("waits_on", json!([])), ("waiting_bg", json!(false)),
                   ("helpers", json!([])), ("asks", json!([])), ("open_questions", json!(0))] {
        o.insert(k.into(), v);
    }
    if let Some(a) = o.get_mut("activity").and_then(Value::as_object_mut) {
        a.insert("pending".into(), json!(false));
    }
    r
}

