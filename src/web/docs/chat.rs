//! Chat: short messages about what changed, per project ("thread"), kept in `state/chat.jsonl` (job.py `Chat`). `step` compares each
//! correspondence.md (the DocView rows) with what the last look saw (`state/chat_facts.json`) and adds a message for a changed Now
//! line, a new or replaced picture, and a new Waiting on you bullet (marked done when the bullet goes); and one per job of a session
//! that ended. A project seen for the first time adds only what the tracker dates to today.

use super::text::{chat_heads, doc_lines, doc_sections};
use super::track::{dumps_indent1, persist, DocTrack};
use super::util::{plain_md, py_dumps, sha1_n};
use crate::core::state::Mode;
use crate::core::{fallback, Error};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Messages kept: at most this many seconds old, at most this many.
const KEEP: (f64, usize) = (7.0 * 86400.0, 500);
/// Now-line rewrites by one session within this many seconds of the first stay one message.
const BURST_S: f64 = 300.0;
const JOB_END: [(&str, &str); 6] = [("done", "done"), ("failed", "failed"), ("check-no", "check"), ("badsetup", "setup"), ("stopped", "stopped"), ("lost", "failed")];

pub type Msg = Map<String, Value>;

/// The current name of session `sid` (its title in the Claude app, as the agents list has it), following a replaced id (/clear) one
/// step; None when no agent has that id or its name is only an id prefix.
pub fn session_name(sid: Option<&str>, agents: &[Value], replaced: Option<&Value>) -> Option<String> {
    let sid = sid.filter(|s| !s.is_empty())?;
    let mut ids = vec![sid.to_string()];
    if let Some(r) = replaced.and_then(|r| r.get(sid)).and_then(Value::as_str).filter(|r| !r.is_empty()) {
        ids.push(r.to_string());
    }
    for i in ids {
        for a in agents {
            if a.get("id").and_then(Value::as_str) == Some(i.as_str()) {
                // Python: str(a.get("name") or "").strip()
                // fallback: an agent with no name has an empty one, which is no usable name
                let n = a.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
                return if !n.is_empty() && !rx!(r"^[0-9a-f]{8}$").is_match(&n) { Some(n) } else { None };
            }
        }
    }
    None
}

/// The one session name that a job's `--by` is an earlier or shortened form of ("Analytical widget-fit" for a session now titled
/// "Analytical widget-fitting"): they share a long common start (12+ letters and digits, and most of the shorter one). None when no
/// name, or more than one, fits.
pub fn by_owner(by: &str, names: &[String]) -> Option<String> {
    let nz = |x: &str| x.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect::<String>();
    let b = nz(by);
    let mut hits = vec![];
    for n in names {
        let m = nz(n);
        let k = b.chars().zip(m.chars()).take_while(|(x, y)| x == y).count();
        if k >= 12 && k as f64 >= 0.6 * b.chars().count().min(m.chars().count()) as f64 {
            hits.push(n.clone());
        }
    }
    if hits.len() == 1 {
        hits.pop()
    } else {
        None
    }
}

/// Local midnight before epoch `t`.
pub fn day_start(t: f64) -> Result<f64, Error> {
    let ts = jiff::Timestamp::from_second(t.floor() as i64).map_err(|e| Error::Parse(format!("time {t}: {e}")))?;
    let z = ts.to_zoned(crate::core::when::local_zone()).start_of_day().map_err(|e| Error::Parse(format!("time {t}: {e}")))?;
    Ok(z.timestamp().as_second() as f64)
}

#[derive(Clone, PartialEq, Default, Debug)]
struct HeadFact {
    now: Option<String>,
    imgs: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Default, Debug)]
struct ProjFacts {
    heads: BTreeMap<String, HeadFact>,
    wait: Vec<String>,
}

impl ProjFacts {
    fn to_json(&self) -> Value {
        json!({
            "heads": Value::Object(self.heads.iter().map(|(k, h)| (k.clone(), json!({"now": h.now, "imgs": h.imgs}))).collect()),
            "wait": self.wait,
        })
    }

    fn from_json(name: &str, v: &Value) -> Result<ProjFacts, Error> {
        let bad = |w: &str| Error::Other(format!("chat_facts.json: project {name:?}: {w}"));
        let mut p = ProjFacts::default();
        for (k, h) in v.get("heads").and_then(Value::as_object).ok_or_else(|| bad("no `heads` object"))? {
            let mut f = HeadFact { now: h.get("now").and_then(Value::as_str).map(String::from), imgs: BTreeMap::new() };
            for (file, st) in h.get("imgs").and_then(Value::as_object).ok_or_else(|| bad("a head has no `imgs` object"))? {
                f.imgs.insert(file.clone(), st.as_str().ok_or_else(|| bad("a picture stamp is not text"))?.to_string());
            }
            p.heads.insert(k.clone(), f);
        }
        for w in v.get("wait").and_then(Value::as_array).ok_or_else(|| bad("no `wait` list"))? {
            p.wait.push(w.as_str().ok_or_else(|| bad("a wait id is not text"))?.to_string());
        }
        Ok(p)
    }
}

struct Inner {
    msgs: HashMap<String, Msg>,
    bykey: HashMap<String, String>,
    last_now: HashMap<(String, String), String>,
    seq: i64,
    lines: usize,
    /// Session id -> its title at the last step (kept after the session ends).
    names: HashMap<String, String>,
    /// Headings, bullets and jobs whose session could not be found by id or title.
    unmatched: HashSet<String>,
    /// Project -> what its row looked like at the last read.
    cache: HashMap<String, String>,
    block: Option<Value>,
    floor: Option<f64>,
    projects: BTreeMap<String, ProjFacts>,
}

pub struct Chat {
    path: PathBuf,
    fpath: PathBuf,
    inner: Mutex<Inner>,
}

/// What one `step` reads.
pub struct StepIn<'a> {
    pub rows: &'a [Value],
    pub agents: &'a [Value],
    pub jobs: &'a [Value],
    pub now: f64,
    pub replaced: Option<&'a Value>,
    pub track: &'a DocTrack,
    /// The thread of a job and its session (job.py `chat_job_project`).
    pub job_project: &'a dyn Fn(&Value, &str) -> String,
}

fn s_of<'a>(m: &'a Msg, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).expect("a chat message has this text key")
}

fn f_of(m: &Msg, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).expect("a chat message has this number key")
}

fn line_of(m: &Msg) -> String {
    serde_json::to_string(m).expect("a message serialises")
}

impl Inner {
    fn index(&mut self) {
        self.bykey = self.msgs.values().filter_map(|m| m.get("key").and_then(Value::as_str).map(|k| (k.to_string(), s_of(m, "id").to_string()))).collect();
        self.last_now.clear();
        let mut by_time: Vec<&Msg> = self.msgs.values().collect();
        by_time.sort_by(|a, b| f_of(a, "t").total_cmp(&f_of(b, "t")).then(f_of(a, "seq").total_cmp(&f_of(b, "seq"))));
        for m in by_time {
            if m.get("kind").and_then(Value::as_str) == Some("now") {
                self.last_now.insert((s_of(m, "project").to_string(), s_of(m, "sid").to_string()), s_of(m, "id").to_string());
            }
        }
    }
}

impl Chat {
    pub fn load(state: &Path, now: f64) -> Result<Chat, Error> {
        let path = state.join("chat.jsonl");
        let fpath = state.join("chat_facts.json");
        let mut inner = Inner { msgs: HashMap::new(), bykey: HashMap::new(), last_now: HashMap::new(), seq: 0, lines: 0, names: HashMap::new(), unmatched: HashSet::new(), cache: HashMap::new(), block: None, floor: None, projects: BTreeMap::new() };
        match std::fs::read_to_string(&fpath) {
            Ok(t) => {
                // a file that is not the expected shape starts the facts again, and a project record that is damaged is dropped: each is
                // named and counted (Python read the file as it could and went on), so the dashboard still starts
                let damaged = |why: String| {
                    fallback::used("chat_facts.json", why, "no earlier facts for the damaged part (the chat may repeat a message once)");
                };
                match serde_json::from_str::<Value>(&t) {
                    Err(e) => damaged(format!("{} is not JSON: {e}", fpath.display())),
                    Ok(v) => match v.get("projects").and_then(Value::as_object) {
                        None => damaged(format!("{} has no `projects` object", fpath.display())),
                        Some(ps) => {
                            inner.floor = v.get("floor").and_then(Value::as_f64);
                            for (n, p) in ps {
                                match ProjFacts::from_json(n, p) {
                                    Ok(f) => {
                                        inner.projects.insert(n.clone(), f);
                                    }
                                    Err(e) => damaged(e.to_string()),
                                }
                            }
                        }
                    },
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("read", &fpath, e)),
        }
        match std::fs::read(&path) {
            Ok(raw) => {
                let text = String::from_utf8_lossy(&raw);
                let mut n = 0;
                for ln in text.lines() {
                    n += 1;
                    match serde_json::from_str::<Value>(ln) {
                        Ok(Value::Object(m)) if m.get("id").is_some_and(Value::is_string) && m.get("seq").is_some_and(Value::is_i64) => {
                            inner.seq = inner.seq.max(m["seq"].as_i64().expect("checked"));
                            inner.msgs.insert(s_of(&m, "id").to_string(), m);
                        }
                        Ok(_) => {}
                        // a line cut short by a crash or a concurrent writer: the other lines still count, and the damage is logged
                        Err(e) => {
                            fallback::used("chat.jsonl line", format!("line {n} of {}: {e}", path.display()), "skipping that line");
                        }
                    }
                }
                inner.lines = n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("read", &path, e)),
        }
        inner.index();
        let chat = Chat { path, fpath, inner: Mutex::new(inner) };
        {
            let mut g = chat.inner.lock().expect("chat lock");
            chat.trim(&mut g, now)?;
        }
        Ok(chat)
    }

    fn append(&self, g: &mut Inner, m: &Msg) -> Result<(), Error> {
        if !crate::core::state::is_shadow() {
            if !self.path.exists() {
                persist(&self.path, "", Mode::Secret)?;
            }
            crate::core::state::append(&self.path, format!("{}\n", line_of(m)).as_bytes())?;
        }
        g.lines += 1;
        Ok(())
    }

    /// Drop messages past `KEEP`; rewrite the file when it holds many replaced or dropped lines.
    fn trim(&self, g: &mut Inner, now: f64) -> Result<bool, Error> {
        let mut keep: Vec<(String, f64, f64)> = g.msgs.values().map(|m| (s_of(m, "id").to_string(), f_of(m, "t"), f_of(m, "seq"))).collect();
        keep.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.2.total_cmp(&b.2)));
        let mut drop: Vec<(String, f64)> = keep.iter().filter(|m| m.1 < now - KEEP.0).map(|m| (m.0.clone(), m.1)).collect();
        keep.retain(|m| m.1 >= now - KEEP.0);
        if keep.len() > KEEP.1 {
            let cut = keep.len() - KEEP.1;
            drop.extend(keep[..cut].iter().map(|m| (m.0.clone(), m.1)));
        }
        if !drop.is_empty() {
            for (id, _) in &drop {
                g.msgs.remove(id);
            }
            // a job whose message was dropped for room must not come back as new
            // fallback: no floor yet counts as time 0, as Python (floor or 0)
            let top = drop.iter().map(|d| d.1).fold(g.floor.unwrap_or(0.0), f64::max);
            g.floor = Some(top);
            g.index();
        }
        if !drop.is_empty() || g.lines > 2 * g.msgs.len() + 200 {
            let mut all: Vec<&Msg> = g.msgs.values().collect();
            all.sort_by(|a, b| f_of(a, "seq").total_cmp(&f_of(b, "seq")));
            let text: String = all.iter().map(|m| format!("{}\n", line_of(m))).collect();
            persist(&self.path, &text, Mode::Secret)?;
            g.lines = g.msgs.len();
        }
        Ok(!drop.is_empty())
    }

    fn add(&self, g: &mut Inner, key: &str, fields: Vec<(&str, Value)>) -> Result<Option<String>, Error> {
        if g.bykey.contains_key(key) {
            return Ok(None);
        }
        g.seq += 1;
        let mut m = Msg::new();
        for (k, v) in fields {
            m.insert(k.into(), v);
        }
        let t = m.get("t").cloned().expect("a message has a time");
        let id = format!("m{}", g.seq);
        m.insert("id".into(), json!(id));
        m.insert("seq".into(), json!(g.seq));
        m.insert("n".into(), json!(g.seq)); // never changes, so a revision is not unread
        m.insert("key".into(), json!(key));
        m.insert("t0".into(), t);
        g.msgs.insert(id.clone(), m.clone());
        g.bykey.insert(key.to_string(), id.clone());
        if m.get("kind").and_then(Value::as_str) == Some("now") {
            g.last_now.insert((s_of(&m, "project").to_string(), s_of(&m, "sid").to_string()), id.clone());
        }
        self.append(g, &m)?;
        Ok(Some(id))
    }

    fn rev(&self, g: &mut Inner, id: &str, kw: Vec<(&str, Value)>) -> Result<(), Error> {
        g.seq += 1;
        let seq = g.seq;
        let m = g.msgs.get_mut(id).expect("a revised message exists");
        for (k, v) in kw {
            m.insert(k.into(), v);
        }
        m.insert("seq".into(), json!(seq));
        let m = m.clone();
        self.append(g, &m)
    }

    #[allow(clippy::too_many_arguments)]
    fn now_msg(&self, g: &mut Inner, project: &str, sid: &str, who: &str, text: &str, t: f64, burst: bool) -> Result<(), Error> {
        let last = g.last_now.get(&(project.to_string(), sid.to_string())).cloned();
        if let Some(id) = last.filter(|id| g.msgs.contains_key(id)) {
            let m = &g.msgs[&id];
            if s_of(m, "text") == text {
                return Ok(());
            }
            // fallback: a message with no first-write time counts from its own time, as Python
            let t0 = m.get("t0").and_then(Value::as_f64).unwrap_or_else(|| f_of(m, "t"));
            if burst && (0.0..BURST_S).contains(&(t - t0)) {
                return self.rev(g, &id, vec![("text", json!(text)), ("t", json!(t))]);
            }
        }
        let key = format!("now:{project}:{sid}:{}", g.seq + 1);
        self.add(g, &key, vec![("t", json!(t)), ("project", json!(project)), ("sid", json!(sid)), ("who", json!(who)), ("kind", json!("now")), ("text", json!(text))])?;
        Ok(())
    }

    /// The VPN's notices (status `vpn.notices`) as messages of the thread `VPN`, each once, with the sign-in link when one is set.
    pub fn vpn_notices(&self, vpn: &Value, now: f64) -> Result<(), Error> {
        let Some(notices) = vpn.get("notices").and_then(Value::as_array) else { return Ok(()) };
        let mut g = self.inner.lock().expect("chat lock");
        // fallback: before the first step there is no floor, and only the age counts
        let floor = g.floor.unwrap_or(0.0).max(now - KEEP.0);
        for n in notices {
            let (Some(kind), Some(t), Some(text)) = (n.get("kind").and_then(Value::as_str), n.get("t").and_then(Value::as_f64), n.get("text").and_then(Value::as_str)) else {
                return Err(Error::Other(format!("a VPN notice has no kind, t or text: {n}")));
            };
            if t <= floor {
                continue;
            }
            let mut fields = vec![("t", json!(t)), ("project", json!("VPN")), ("sid", json!("")), ("who", json!("Cluster VPN")), ("kind", json!("vpn")), ("text", json!(text))];
            if let Some(url) = vpn.get("signin_url") {
                fields.push(("url", url.clone()));
            }
            // the warning and the drop link to the Reconnect button, where there is one
            if crate::web::vpn::has_button(vpn) && kind != "started" && kind != "view" {
                fields.push(("button", json!(true)));
            }
            self.add(&mut g, &format!("vpn:{kind}:{t}"), fields)?;
        }
        Ok(())
    }

    /// A line for each new waiting item (`web::waiting`). `step` files its own line for a correspondence item of a known session.
    pub fn waiting_notices(&self, notices: &[crate::web::waiting::Notice]) -> Result<(), Error> {
        let mut g = self.inner.lock().expect("chat lock");
        for n in notices.iter().filter(|n| n.kind != crate::web::waiting::Kind::Item || n.session.is_none()) {
            let fields = vec![("t", json!(n.t)), ("project", json!(n.project)), ("sid", json!(n.session.as_deref().unwrap_or(""))), ("who", json!(n.project_label)), ("kind", json!("wait")), ("text", json!(n.text)), ("needs", json!(false))]; // fallback: an item nobody is known to have filed has no session
            self.add(&mut g, &format!("waitnew:{}:{}", n.key, n.t), fields)?;
        }
        Ok(())
    }

    pub fn step(&self, a: &StepIn) -> Result<(), Error> {
        let now = a.now;
        let mut g = self.inner.lock().expect("chat lock");
        let ids: HashSet<String> = a.agents.iter().filter_map(|x| x.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from)).chain(g.msgs.values().map(|m| s_of(m, "sid").to_string())).collect();
        let names: BTreeMap<String, String> = ids.iter().filter_map(|i| session_name(Some(i), a.agents, a.replaced).map(|n| (i.clone(), n))).collect();
        let mut by_title: HashMap<String, Option<String>> = HashMap::new();
        for (sid, n) in &names {
            let k = plain_md(n).to_lowercase();
            let v = if by_title.contains_key(&k) { None } else { Some(sid.clone()) };
            by_title.insert(k, v);
        }
        let seq0 = g.seq;
        let mut changed = false;
        g.names.extend(names.iter().map(|(k, v)| (k.clone(), v.clone())));
        if g.floor.is_none() {
            g.floor = Some(day_start(now)?);
            changed = true;
        }
        let today = day_start(now)?;
        for r in a.rows {
            let (Some(name), Some(text)) = (r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()), r.get("text").and_then(Value::as_str)) else { continue };
            let empty = vec![];
            // fallback: a row with no waiting list has no items, as Python (or [])
            let waits = r.get("waiting").and_then(Value::as_array).unwrap_or(&empty);
            // fallback: a row with no version or photos hashes as empty, only to detect a change
            let sig = format!("{}|{}|{:?}", r.get("ver").map(Value::to_string).unwrap_or_default(), py_dumps(r.get("imgs").unwrap_or(&json!({})), true), waits.iter().map(|w| w.get("id").map(Value::to_string)).collect::<Vec<_>>());
            if g.cache.get(name) == Some(&sig) {
                continue;
            }
            g.cache.insert(name.to_string(), sig);
            let old_p = g.projects.get(name).cloned();
            let seed = old_p.is_none();
            // fallback: a project seen for the first time has no earlier facts, and seed says so
            let old = old_p.unwrap_or_default();
            let l = doc_lines(text);
            let secs = doc_sections(&l);
            let heads = chat_heads(&l, &secs);
            // fallback: a row with no photo stamps has none
            let stamps = r.get("imgs").and_then(Value::as_object).cloned().unwrap_or_default();
            let mut new = ProjFacts { heads: BTreeMap::new(), wait: waits.iter().filter_map(|w| w.get("id").and_then(Value::as_str).map(String::from)).collect() };
            for h in &heads {
                // fallback: a heading seen for the first time has no earlier fact
                let was = old.heads.get(&h.hkey).cloned().unwrap_or_default();
                // fallback: a picture with no stamp is stamped empty, which marks it missing
                let rec = HeadFact { now: h.now.clone(), imgs: h.imgs.iter().map(|(f, _)| (f.clone(), stamps.get(f).and_then(Value::as_str).unwrap_or("").to_string())).collect() };
                new.heads.insert(h.hkey.clone(), rec.clone());
                let sid = h.sid.clone().or_else(|| by_title.get(&h.title.to_lowercase()).and_then(|o| o.clone()));
                let Some(sid) = sid else {
                    if h.now.as_deref().is_some_and(|n| !n.is_empty()) || !h.imgs.is_empty() {
                        g.unmatched.insert(format!("head:{name}:{}", h.hkey));
                    }
                    continue;
                };
                // fallback: a session with no title shows the heading title
                let who = names.get(&sid).cloned().unwrap_or_else(|| h.title.clone());
                if let Some(n) = h.now.as_deref().filter(|n| !n.is_empty()) {
                    if h.now != was.now {
                        let t = if seed { a.track.sec_t(name, &h.key, "tt") } else { now };
                        if !seed || t >= today {
                            self.now_msg(&mut g, name, &sid, &who, n, t, !seed)?;
                        }
                    }
                }
                for (f, (cap, skey)) in &h.imgs {
                    let st = rec.imgs.get(f).expect("every picture has a stamp").clone();
                    if st.is_empty() || was.imgs.get(f) == Some(&st) {
                        continue;
                    }
                    let t = if seed { a.track.sec_t(name, skey, "t") } else { now };
                    if !seed || t >= today {
                        self.add(&mut g, &format!("img:{name}:{sid}:{f}:{st}"), vec![("t", json!(t)), ("project", json!(name)), ("sid", json!(sid)), ("who", json!(who)), ("kind", json!("image")), ("text", json!(cap)), ("img", json!(f)), ("v", json!(st))])?;
                    }
                }
            }
            for w in waits {
                let Some(id) = w.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()) else { continue };
                if old.wait.iter().any(|x| x == id) {
                    continue;
                }
                let Some(sid) = w.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    g.unmatched.insert(format!("wait:{id}"));
                    continue;
                };
                // fallback: an item the tracker has not dated yet counts as 0, as Python
                let t = if seed { w.get("t").and_then(Value::as_f64).unwrap_or(0.0) } else { now };
                let key = format!("wait:{id}");
                let have = g.bykey.get(&key).filter(|i| g.msgs.contains_key(*i)).cloned();
                if let Some(mid) = have {
                    if g.msgs[&mid].get("needs").and_then(Value::as_bool) != Some(true) {
                        self.rev(&mut g, &mid, vec![("needs", json!(true)), ("done", json!(false))])?;
                    }
                } else if !seed || t >= today {
                    // fallback: a session with no title shows its agent text, or nothing
                    let who = names.get(sid).cloned().or_else(|| w.get("agent").and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from)).unwrap_or_default();
                    // fallback: an item with no text shows empty text, as Python (or "")
                    self.add(&mut g, &key, vec![("t", json!(if t != 0.0 { t } else { now })), ("project", json!(name)), ("sid", json!(sid)), ("who", json!(who)), ("kind", json!("wait")), ("text", json!(w.get("text").and_then(Value::as_str).unwrap_or(""))), ("needs", json!(true))])?;
                }
            }
            let live: HashSet<&String> = new.wait.iter().collect();
            for i in &old.wait {
                let mid = g.bykey.get(&format!("wait:{i}")).filter(|m| g.msgs.contains_key(*m)).cloned();
                if let Some(mid) = mid {
                    if !live.contains(i) && g.msgs[&mid].get("needs").and_then(Value::as_bool) == Some(true) {
                        self.rev(&mut g, &mid, vec![("needs", json!(false)), ("done", json!(true))])?;
                    }
                }
            }
            if g.projects.get(name) != Some(&new) {
                g.projects.insert(name.to_string(), new);
                changed = true;
            }
        }
        // fallback: no floor yet counts as time 0, as Python (floor or 0)
        let floor = g.floor.unwrap_or(0.0).max(now - KEEP.0);
        let all_names: Vec<String> = names.values().cloned().collect();
        for j in a.jobs {
            // fallback: a job with no state is not an ended job, as Python
            let s = j.get("state").and_then(Value::as_str).unwrap_or("");
            let Some(&(_, outcome)) = JOB_END.iter().find(|(k, _)| *k == s) else { continue };
            let Some(end) = j.get("ended").and_then(Value::as_f64).filter(|e| *e != 0.0) else { continue };
            let jid = j.get("id").and_then(Value::as_str).expect("a job has an id");
            if end < floor || g.bykey.contains_key(&format!("job:{jid}")) {
                continue;
            }
            let mut sid = j.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
            if sid.is_none() {
                if let Some(by) = j.get("by").and_then(Value::as_str).filter(|b| !b.is_empty()) {
                    sid = names.iter().find(|(_, n)| n.as_str() == by).map(|(i, _)| i.clone()).or_else(|| by_owner(by, &all_names).and_then(|o| names.iter().find(|(_, n)| **n == o).map(|(i, _)| i.clone())));
                }
            }
            let Some(sid) = sid else {
                g.unmatched.insert(format!("job:{jid}"));
                continue;
            };
            let fk = j.get("fail_kind").and_then(Value::as_str);
            let by = j.get("by").and_then(Value::as_str).filter(|b| !b.is_empty());
            // fallback: a job with no why shows its readable name, as Python
            let why = j.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).map(String::from).unwrap_or_else(|| crate::web::labels::nice_job(j.get("name").and_then(Value::as_str)));
            let project = (a.job_project)(j, &sid);
            self.add(&mut g, &format!("job:{jid}"), vec![
                ("t", json!(end)),
                ("project", json!(project)),
                ("sid", json!(sid)),
                // fallback: a session with no title shows the --by text, or nothing
                ("who", json!(names.get(&sid).cloned().or_else(|| by.map(String::from)).unwrap_or_default())),
                ("kind", json!("job")),
                ("text", json!(why)),
                // a record from before these states is `failed` and carries only the fail_kind
                ("outcome", json!(if fk == Some("check") { "check" } else { outcome })),
                ("fail", json!(fk == Some("broke"))),
            ])?;
        }
        if g.seq != seq0 {
            changed = self.trim(&mut g, now)? || changed;
        }
        if changed {
            let v = json!({"floor": g.floor, "projects": Value::Object(g.projects.iter().map(|(k, p)| (k.clone(), p.to_json())).collect())});
            persist(&self.fpath, &dumps_indent1(&v), Mode::Secret)?;
        }
        let sids: HashSet<String> = g.msgs.values().map(|m| s_of(m, "sid").to_string()).collect();
        let keepn: HashMap<String, String> = g.names.iter().filter(|(s, _)| sids.contains(*s) || names.contains_key(*s)).map(|(k, v)| (k.clone(), v.clone())).collect();
        g.names = keepn;
        let mut thr: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        for m in g.msgs.values() {
            let c = thr.entry(s_of(m, "project").to_string()).or_insert((0, 0));
            // fallback: a message with no number takes the number in its id, as Python
            let n = m.get("n").and_then(Value::as_i64).filter(|n| *n != 0).unwrap_or_else(|| s_of(m, "id")[1..].parse().expect("a message id is m and a number"));
            *c = (c.0.max(n), c.1 + 1);
        }
        // fallback: a session with no title hashes as null, as Python
        let mut sv: Vec<(&String, Value)> = sids.iter().map(|s| (s, g.names.get(s).map_or(Value::Null, |n| json!(n)))).collect();
        sv.sort_by(|x, y| x.0.cmp(y.0));
        let nv = sha1_n(&py_dumps(&json!([g.seq, sv.iter().map(|(s, n)| json!([s, n])).collect::<Vec<_>>()]), false), 8);
        g.block = Some(json!({"v": nv, "seq": g.seq, "threads": Value::Object(thr.iter().map(|(k, (a, b))| (k.clone(), json!([a, b]))).collect())}));
        Ok(())
    }

    /// The status key `chat`: `{v, seq, threads: {project: [newest message number, count]}}`; null before the first step.
    pub fn status(&self) -> Value {
        // fallback: before the first step the status key is null, as Python
        self.inner.lock().expect("chat lock").block.clone().unwrap_or(Value::Null)
    }

    /// `GET /api/chat`: the messages of one thread (or "all") changed after `since` (a seq), oldest first, with each session's current
    /// title (names) and each project's label (labels).
    pub fn view(&self, thread: &str, since: i64) -> Value {
        let g = self.inner.lock().expect("chat lock");
        let mut ms: Vec<Msg> = g.msgs.values().filter(|m| m["seq"].as_i64().expect("seq is a whole number") > since && (thread == "all" || s_of(m, "project") == thread)).cloned().collect();
        ms.sort_by(|a, b| f_of(a, "t").total_cmp(&f_of(b, "t")).then(f_of(a, "seq").total_cmp(&f_of(b, "seq"))));
        let sids: HashSet<&str> = g.msgs.values().map(|m| s_of(m, "sid")).collect();
        let names: Map<String, Value> = sids.iter().filter_map(|s| g.names.get(*s).filter(|n| !n.is_empty()).map(|n| (s.to_string(), json!(n)))).collect();
        let projects: HashSet<&str> = g.msgs.values().map(|m| s_of(m, "project")).collect();
        // fallback: a project with no label shows its folder name, as Python
        let labels: Map<String, Value> = projects.iter().map(|p| (p.to_string(), json!(crate::web::labels::project_label(Some(p)).unwrap_or_else(|| p.to_string())))).collect();
        for m in ms.iter_mut() {
            m.remove("key");
            m.remove("t0");
        }
        json!({"seq": g.seq, "v": g.block.as_ref().map(|b| b["v"].clone()), "messages": ms, "names": names, "labels": labels, "unmatched": g.unmatched.len()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    const SID: &str = "00000000-0000-4000-8000-0000000000a1";
    const TEXT: &str = "# P\n\n## Alpha session\n<!-- session: 00000000-0000-4000-8000-0000000000a1 -->\nNow: one\n\n### Waiting on you\n\n- ask x\n";

    fn row(text: &str, waiting: Vec<Value>) -> Value {
        json!({"name": "p", "text": text, "ver": sha1_n(text, 8), "imgs": {}, "waiting": waiting})
    }

    fn wait(id: &str, t: f64) -> Value {
        json!({"id": id, "session": SID, "agent": "Alpha session", "text": "ask x", "t": t})
    }

    fn step(c: &Chat, tr: &DocTrack, rows: &[Value], jobs: &[Value], now: f64) {
        let jp = |_: &Value, _: &str| "p".to_string();
        c.step(&StepIn { rows, agents: &[], jobs, now, replaced: None, track: tr, job_project: &jp }).unwrap();
    }

    #[test]
    fn day_start_is_local_midnight() {
        // 2026-12-17 12:34:56 UTC with TZ unset in the test run is local; the start of the day is within 24 h and is a multiple of the zone's day
        let t = 1_797_510_896.0;
        let s = day_start(t).unwrap();
        assert!(s <= t && t - s < 86400.0 + 3600.0);
        assert_eq!(day_start(s).unwrap(), s);
    }

    #[test]
    fn a_new_project_adds_only_what_is_dated_today_and_later_changes_add_messages() {
        let d = scratch("chat-flow");
        let tr = DocTrack::load(&d).unwrap();
        let now = 1_797_510_896.0;
        tr.update("p", None, TEXT, now - 60.0, now - 60.0);
        let c = Chat::load(&d, now).unwrap();
        step(&c, &tr, &[row(TEXT, vec![wait("w1", now - 60.0)])], &[], now);
        let v = c.view("all", 0);
        let kinds: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["now", "wait"]);
        // a changed Now line within 5 minutes of the first revises that message (same id, higher seq)
        let t2 = TEXT.replace("Now: one", "Now: two");
        tr.update("p", None, &t2, now, now + 10.0);
        step(&c, &tr, &[row(&t2, vec![wait("w1", now - 60.0)])], &[], now + 10.0);
        let v = c.view("all", 0);
        assert_eq!(v["messages"].as_array().unwrap().len(), 2);
        let now_msg = v["messages"].as_array().unwrap().iter().find(|m| m["kind"] == "now").unwrap().clone();
        assert_eq!((now_msg["text"].clone(), now_msg["id"].clone()), (json!("two"), json!("m1")));
        assert!(v["seq"].as_i64().unwrap() > 2);
        // 10 minutes later a new Now line is a new message
        let t3 = t2.replace("Now: two", "Now: three");
        step(&c, &tr, &[row(&t3, vec![wait("w1", now - 60.0)])], &[], now + 700.0);
        assert_eq!(c.view("all", 0)["messages"].as_array().unwrap().len(), 3);
        // the item goes: its message is marked done
        step(&c, &tr, &[row(&t3, vec![])], &[], now + 710.0);
        let w = c.view("all", 0)["messages"].as_array().unwrap().iter().find(|m| m["kind"] == "wait").unwrap().clone();
        assert_eq!((w["needs"].clone(), w["done"].clone()), (json!(false), json!(true)));
        // a restart reads the same messages back
        let c2 = Chat::load(&d, now + 800.0).unwrap();
        assert_eq!(c2.view("all", 0)["messages"], c.view("all", 0)["messages"]);
    }

    #[test]
    fn a_finished_job_of_a_known_session_becomes_one_message_once() {
        let d = scratch("chat-jobs");
        let tr = DocTrack::load(&d).unwrap();
        let now = 1_797_510_896.0;
        let c = Chat::load(&d, now).unwrap();
        let jobs = [
            json!({"id": "0101-100000-aaa1", "state": "failed", "ended": now - 10.0, "session": SID, "by": "x", "why": "a run", "name": "n", "fail_kind": "broke"}),
            json!({"id": "0101-100000-aaa2", "state": "failed", "ended": now - 10.0, "session": SID, "name": "my_job.py", "fail_kind": "check"}),
            json!({"id": "0101-100000-aaa3", "state": "running", "ended": null, "session": SID}),
            json!({"id": "0101-100000-aaa4", "state": "done", "ended": now - 10.0, "name": "n"}),
            json!({"id": "0101-100000-aaa5", "state": "check-no", "ended": now - 10.0, "session": SID, "name": "n", "why": "gate", "fail_kind": "check"}),
            json!({"id": "0101-100000-aaa6", "state": "badsetup", "ended": now - 10.0, "session": SID, "name": "n", "why": "stale", "fail_kind": "setup"}),
        ];
        step(&c, &tr, &[], &jobs, now);
        step(&c, &tr, &[], &jobs, now + 1.0);
        let v = c.view("all", 0);
        let m = v["messages"].as_array().unwrap();
        assert_eq!(m.len(), 4);
        assert_eq!((m[0]["outcome"].clone(), m[0]["fail"].clone(), m[0]["text"].clone()), (json!("failed"), json!(true), json!("a run")));
        assert_eq!((m[1]["outcome"].clone(), m[1]["fail"].clone(), m[1]["text"].clone()), (json!("check"), json!(false), json!("my job")));
        assert_eq!((m[2]["outcome"].clone(), m[2]["fail"].clone()), (json!("check"), json!(false)));
        assert_eq!((m[3]["outcome"].clone(), m[3]["fail"].clone()), (json!("setup"), json!(false)));
        assert_eq!(v["unmatched"], 1, "the job with no session is counted, not guessed");
    }

    #[test]
    fn the_status_block_and_version() {
        let d = scratch("chat-block");
        let tr = DocTrack::load(&d).unwrap();
        let c = Chat::load(&d, 1_797_510_896.0).unwrap();
        assert!(c.status().is_null());
        step(&c, &tr, &[], &[json!({"id": "0101-100000-aaa1", "state": "done", "ended": 1_797_510_800.0, "session": SID, "name": "n", "why": "w"})], 1_797_510_896.0);
        let b = c.status();
        // expected from Python: sha1(json.dumps([1, [["00000000-0000-4000-8000-0000000000a1", None]]]))[:8]
        assert_eq!(b["v"], "3cd40cb3");
        assert_eq!((b["seq"].clone(), b["threads"].clone()), (json!(1), json!({"p": [1, 1]})));
    }

    #[test]
    fn session_names_and_by_owner_as_python() {
        let agents = [json!({"id": "a", "name": "  Alpha  "}), json!({"id": "b", "name": "0123abcd"}), json!({"id": "c", "name": "Analytical widget-fitting"})];
        assert_eq!(session_name(Some("a"), &agents, None).as_deref(), Some("Alpha"));
        assert_eq!(session_name(Some("b"), &agents, None), None);
        assert_eq!(session_name(Some("z"), &agents, Some(&json!({"z": "a"}))).as_deref(), Some("Alpha"));
        // expected from Python by_owner("Analytical widget-fit", names)
        assert_eq!(by_owner("Analytical widget-fit", &["Alpha".into(), "Analytical widget-fitting".into()]).as_deref(), Some("Analytical widget-fitting"));
        assert_eq!(by_owner("Alpha", &["Alpha".into()]), None);
    }

    #[test]
    fn a_damaged_facts_record_is_dropped_and_the_dashboard_still_loads() {
        // job.py `Chat.__init__` needs only `projects` to be an object; the shape of one project's record never stopped the start
        let d = scratch("chat-bad");
        let one = "{\"floor\": null, \"projects\": {\"x\": {\"heads\": {}, \"wait\": [null]}}}";
        std::fs::write(d.join("chat_facts.json"), one).unwrap();
        let before = fallback::count();
        assert!(Chat::load(&d, 1.0).is_ok());
        assert!(fallback::count() > before, "the dropped record is counted");
        for bad in ["", "not json", "[]", "{\"floor\": 1, \"projects\": {\"p\": {\"heads\": 3}}}"] {
            std::fs::write(d.join("chat_facts.json"), bad).unwrap();
            assert!(Chat::load(&d, 1.0).is_ok(), "{bad:?}");
        }
    }
}
