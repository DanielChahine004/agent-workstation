//! The upstream watcher (job.py 10395-10900): one poll of the items in the bug ledger. GitHub pull requests and issues through `gh`
//! (one GraphQL query), Bugzilla through anonymous HTTP GET (at most hourly); what is new becomes news in `state/upstream_watch.json`,
//! and the wake-up message goes to the PR manager when the user's switch is on. The fetchers and the courier are injected.

use super::courier::Courier;
use super::ghcli::GhApi;
use super::jv::{cut, get, int, int0, list, num, num0, pretty, s, snippet, truthy};
use crate::core::state::{write_atomic, FileLock, Mode};
use crate::web::assets::sha1_hex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const NEWS_MAX: usize = 200;
/// Bugzilla is read at most hourly (its REST search answered HTTP 500); 5 min slack so a poll that starts early still counts.
pub const BZ_EVERY_S: f64 = 3600.0 - 300.0;
pub const STALE_S: f64 = 12.0 * 3600.0;
pub const TELL_GAP_S: f64 = 60.0;
const SETTLED_CI: [&str; 3] = ["SUCCESS", "FAILURE", "ERROR"];

pub trait HttpGet: Send + Sync {
    fn get(&self, url: &str) -> Result<String, String>;
}

pub struct Ureq;

impl HttpGet for Ureq {
    fn get(&self, url: &str) -> Result<String, String> {
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(20)).user_agent("jobs-upstream-watch").build();
        match agent.get(url).call() {
            Ok(r) => r.into_string().map_err(|e| e.to_string()),
            Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
            Err(ureq::Error::Transport(t)) => {
                let m = t.to_string();
                if m.contains("timed out") {
                    Err("timed out".into())
                } else {
                    Err(format!("cannot connect ({})", transport_reason(&t)))
                }
            }
        }
    }
}

/// Why a connection failed, as Python's `e.reason` reads: `[Errno 111] Connection refused`. ureq's own text starts with the whole
/// request URL, which would fill the 120 characters the status keeps and hide the reason. A failure with no system error number
/// (a name that does not resolve) gives ureq's message without the URL.
fn transport_reason(t: &ureq::Transport) -> String {
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(t);
    while let Some(e) = src {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return io_reason(io);
        }
        src = e.source();
    }
    // fallback: a connection failure with no message shows its kind, which names the cause
    t.message().map_or_else(|| format!("{:?}", t.kind()), String::from)
}

/// `[Errno N] text` for an I/O error that carries a system error number, else its text.
fn io_reason(io: &std::io::Error) -> String {
    match io.raw_os_error() {
        Some(n) => {
            let text = io.to_string();
            // fallback: an error text without the standard suffix is shown whole
            format!("[Errno {n}] {}", text.strip_suffix(&format!(" (os error {n})")).unwrap_or(&text))
        }
        None => io.to_string(),
    }
}

/// The watched items and one error for each ledger line that could not be used; Err when the ledger cannot be read at all.
pub type Watchlist = Box<dyn Fn() -> Result<(Vec<Value>, Vec<String>), String> + Send + Sync>;

pub struct UpstreamWatch {
    path: PathBuf,
    watchlist: Watchlist,
    api: Arc<dyn GhApi>,
    http: Arc<dyn HttpGet>,
    courier: Arc<dyn Courier>,
    wake_file: PathBuf,
    default_session: Option<String>,
    /// "Check now": one poll at a time.
    poll_lock: Mutex<()>,
    retries: Mutex<u32>,
}

/// The items of the ledger's watch list, and one error for each line that was left out (its number, its text and why): one bad line
/// never drops the others, and is never dropped without a word.
pub fn parse_watchlist(text: &str) -> (Vec<Value>, Vec<String>) {
    let ok_repo = |r: &str| match r.split_once('/') {
        Some((a, b)) => [a, b].iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-')),
        None => false,
    };
    let (mut out, mut errors) = (vec![], vec![]);
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |why: &str| format!("watch list line {}: {why} ({:?})", n + 1, line.chars().take(80).collect::<String>());
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 5 {
            errors.push(bad("fewer than 5 tab-separated fields"));
        } else if !["bugzilla", "github_issue", "github_pr"].contains(&f[0]) {
            errors.push(bad("unknown kind"));
        } else if f[2].is_empty() || !f[2].bytes().all(|c| c.is_ascii_digit()) {
            errors.push(bad("the number is not a whole number"));
        } else if f[0] != "bugzilla" && !ok_repo(f[1]) {
            errors.push(bad("not a repository name (owner/name)"));
        } else {
            match f[2].parse::<i64>() {
                Ok(number) => out.push(json!({"kind": f[0], "repo": f[1], "number": number, "url": f[3], "slugs": f[4].split(',').filter(|x| !x.is_empty()).collect::<Vec<_>>()})),
                Err(e) => errors.push(bad(&format!("the number is out of range: {e}"))),
            }
        }
    }
    (out, errors)
}

/// One GraphQL query (never a mutation) that reads every GitHub item in `items`: (kind, repo, number).
pub fn gql(items: &[(String, String, i64)]) -> Result<String, String> {
    let q = |t: &str| serde_json::to_string(t).expect("a string serialises");
    let mut parts = vec!["viewer { login }".to_string()];
    for (n, (kind, repo, num)) in items.iter().enumerate() {
        let (owner, name) = repo.split_once('/').ok_or("bad repository name")?;
        let author = "author { login }";
        let nodes = |f: &str, last: i64| format!("{f}(last: {last}) {{ nodes {{ id body {author} }} }}");
        let body = if kind == "github_pr" {
            format!("pullRequest(number: {num}) {{ state reviewDecision {} reviews(last: 30) {{ nodes {{ id state body {author} }} }} \
                     reviewThreads(last: 30) {{ nodes {{ {} }} }} commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ state }} }} }} }} }}",
                    nodes("comments", 30), nodes("comments", 10))
        } else {
            format!("issue(number: {num}) {{ state {} }}", nodes("comments", 30))
        };
        parts.push(format!("r{n}: repository(owner: {}, name: {}) {{ {body} }}", q(owner), q(name)));
    }
    let text = format!("query {{ {} }}", parts.join(" "));
    static MUTATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if MUTATION.get_or_init(|| regex::Regex::new(r"(?i)\bmutation\b").expect("static pattern")).is_match(&text) {
        return Err("refusing a GraphQL mutation".into());
    }
    Ok(text)
}

/// Python's `str()` of a state value in the ids of events: None for null.
fn py_s(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(t) => t.clone(),
        o => o.to_string(),
    }
}

/// Where one watch item stands: its key, url and slugs.
struct Src<'a> {
    key: &'a str,
    url: &'a str,
    slugs: &'a Value,
}

fn event(src: &Src, ident: &str, now: f64, kind: &str, source: &str, text: &str) -> Value {
    let (key, url, slugs) = (src.key, src.url, src.slugs);
    json!({"id": &sha1_hex(&[format!("{key}|{ident}").as_bytes()])[..12], "t": now as i64, "kind": kind, "source": source, "text": cut(text, 300),
        "url": url, "slugs": slugs, "read": false})
}

fn cap(t: &str) -> String {
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
        // fallback: an empty word has no first letter to capitalise
        None => String::new(),
    }
}

// ---------------------------------------------------------------- Bugzilla XML

#[derive(Default, Debug)]
pub struct Elem {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub kids: Vec<Elem>,
}

impl Elem {
    fn attr(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }
    fn find(&self, n: &str) -> Option<&Elem> {
        self.kids.iter().find(|k| k.name == n)
    }
    fn all<'a>(&'a self, n: &'a str) -> impl Iterator<Item = &'a Elem> {
        self.kids.iter().filter(move |k| k.name == n)
    }
    fn findtext(&self, n: &str) -> String {
        match self.find(n) {
            Some(e) => e.text.trim().to_string(),
            // fallback: a missing element has empty text, as Python's findtext
            None => String::new(),
        }
    }
}

pub fn parse_xml(text: &str) -> Result<Elem, String> {
    use quick_xml::events::Event;
    use quick_xml::XmlVersion;
    let mut r = quick_xml::Reader::from_str(text);
    let mut stack: Vec<Elem> = vec![];
    let mut root: Option<Elem> = None;
    let mk = |e: &quick_xml::events::BytesStart| -> Result<Elem, String> {
        let mut attrs = vec![];
        for a in e.attributes() {
            let a = a.map_err(|e| e.to_string())?;
            attrs.push((a.key.as_ref().to_string(), a.normalized_value(XmlVersion::Implicit1_0).map_err(|e| e.to_string())?.into_owned()));
        }
        Ok(Elem { name: e.name().as_ref().to_string(), attrs, ..Elem::default() })
    };
    loop {
        match r.read_event().map_err(|e| format!("syntax error: {e}"))? {
            Event::Start(e) => stack.push(mk(&e)?),
            Event::Empty(e) => {
                let el = mk(&e)?;
                match stack.last_mut() {
                    Some(p) => p.kids.push(el),
                    None => root = Some(el),
                }
            }
            Event::End(_) => {
                let el = stack.pop().ok_or("syntax error: unbalanced end tag")?;
                match stack.last_mut() {
                    Some(p) => p.kids.push(el),
                    None => root = Some(el),
                }
            }
            Event::Text(t) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Event::CData(t) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&t.into_inner());
                }
            }
            Event::GeneralRef(g) => {
                if let Some(top) = stack.last_mut() {
                    let name = g.into_inner().into_owned();
                    let num = name.strip_prefix("#x").map(|h| u32::from_str_radix(h, 16)).or_else(|| name.strip_prefix('#').map(|d| d.parse::<u32>()));
                    match (name.as_str(), num) {
                        ("amp", _) => top.text.push('&'),
                        ("lt", _) => top.text.push('<'),
                        ("gt", _) => top.text.push('>'),
                        ("quot", _) => top.text.push('"'),
                        ("apos", _) => top.text.push('\''),
                        (_, Some(Ok(c))) if char::from_u32(c).is_some() => top.text.push(char::from_u32(c).expect("checked")),
                        (other, _) => return Err(format!("syntax error: unknown entity &{other};")),
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("syntax error: unclosed tag".into());
    }
    root.ok_or_else(|| "syntax error: no element found".into())
}

fn bz_label(base: &str, num: i64) -> String {
    let host = base.split("://").nth(1).and_then(|r| r.split('/').next()).map(|h| h.rsplit('@').next().expect("one piece")).map(|h| h.split(':').next().expect("one piece")).map(String::from);
    // fallback: a URL with no host reads as empty, which labels the report just "Bugzilla"
    let host = host.unwrap_or_default();
    let words: Vec<&str> = host.split(['.', '-']).filter(|x| !x.is_empty() && !["bugzilla", "www", "bugs"].contains(x)).collect();
    format!("{} Bugzilla {num}", match words.first() {
        Some(w) => cap(w),
        None => "Bugzilla".into(),
    })
}

type Parts = (Map<String, Value>, Vec<Value>, Vec<String>);
/// What one Bugzilla server answered: the change dates, the items to read again, the XML.
type Read<'a> = (BTreeMap<String, String>, Vec<&'a (&'a String, &'a Value)>, Elem);
type Comment = (String, bool, String, String);

impl UpstreamWatch {
    pub fn new(state_dir: &std::path::Path, watchlist: Watchlist, api: Arc<dyn GhApi>, http: Arc<dyn HttpGet>, courier: Arc<dyn Courier>, default_session: Option<String>) -> UpstreamWatch {
        UpstreamWatch {
            path: state_dir.join("upstream_watch.json"),
            wake_file: state_dir.join("upstream_wake.json"),
            watchlist,
            api,
            http,
            courier,
            default_session,
            poll_lock: Mutex::new(()),
            retries: Mutex::new(0),
        }
    }

    // -- the state file
    /// The document, None when there is no file. A file that does not parse is an error, not an empty document.
    pub fn read(&self) -> Result<Option<Value>, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => match serde_json::from_str::<Value>(&t) {
                Ok(v) if v.is_object() => Ok(Some(v)),
                Ok(_) => Err(format!("{} is not a JSON object", self.path.display())),
                Err(e) => Err(format!("{} is not valid JSON: {e}", self.path.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", self.path.display())),
        }
    }

    /// `f` changes the document under a file lock (the poll and the dashboard are different processes); the file is replaced
    /// atomically, only when `f` changed something. Returns what `f` returns.
    pub fn update<T>(&self, f: impl FnOnce(&mut Value) -> T) -> Result<T, String> {
        let _g = FileLock::acquire(&self.path.with_file_name("upstream_watch.json.lock")).map_err(|e| e.to_string())?;
        let existing = self.read()?;
        let mut doc = match &existing {
            Some(d) => d.clone(),
            None => json!({"last": null, "items": {}, "news": []}),
        };
        let r = f(&mut doc);
        if existing.as_ref() != Some(&doc) {
            write_atomic(&self.path, pretty(&doc).as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
        }
        Ok(r)
    }

    /// The status key `upstream`: null without a state file, else the last check and the unread news.
    pub fn block(&self) -> Result<Value, String> {
        let Some(doc) = self.read()? else { return Ok(Value::Null) };
        let last = get(&doc, "last");
        // a news item that is not an object is served as an error entry naming its position, not dropped
        let news: Vec<Value> = list(get(&doc, "news")).iter().enumerate().filter_map(|(i, n)| match n {
            Value::Object(_) if truthy(get(n, "read")) => None,
            Value::Object(o) => Some(Value::Object(o.iter().filter(|(k, _)| *k != "read").map(|(k, v)| (k.clone(), v.clone())).collect())),
            other => Some(json!({"error": format!("news item {} of {} is not an object: {}", i + 1, self.path.display(), other)})),
        }).collect();
        Ok(json!({"t": get(last, "t").clone(), "ok": get(last, "ok") != &json!(false), "errors": match get(last, "errors") { Value::Array(a) if !a.is_empty() => Value::Array(a.clone()), _ => json!([]) },
            "watched": match get(last, "watched") { v if truthy(v) => v.clone(), _ => json!(0) }, "news": news}))
    }

    /// Mark one news item read; false when no such item.
    pub fn mark_seen(&self, id: &str) -> Result<bool, String> {
        self.update(|doc| {
            let mut hit = false;
            if let Some(Value::Array(news)) = doc.get_mut("news") {
                for n in news.iter_mut().filter(|n| s(get(n, "id")) == id) {
                    n["read"] = json!(true);
                    hit = true;
                }
            }
            hit
        })
    }

    fn http_get(&self, url: &str) -> Result<String, String> {
        match self.http.get(url) {
            Ok(t) => Ok(t),
            Err(e) => {
                let mut r = self.retries.lock().expect("retries lock");
                if *r == 0 {
                    return Err(e);
                }
                *r -= 1;
                drop(r);
                self.http.get(url)
            }
        }
    }

    // -- GitHub
    fn github(&self, items: &Map<String, Value>, old: &Value, now: f64) -> Result<Parts, String> {
        if items.is_empty() {
            return Ok((Map::new(), vec![], vec![]));
        }
        let keys: Vec<&String> = items.keys().collect();
        let list_q: Vec<(String, String, i64)> = keys.iter().map(|k| {
            let w = &items[*k];
            (s(get(w, "kind")).to_string(), s(get(w, "repo")).to_string(), int(get(w, "number")).expect("a watch item has a number"))
        }).collect();
        let data = self.api.graphql(&gql(&list_q)?)?;
        let me = s(get(get(&data, "viewer"), "login")).to_lowercase();
        let (mut snaps, mut events, mut errors) = (Map::new(), vec![], vec![]);
        for (n, key) in keys.iter().enumerate() {
            let w = &items[*key];
            let is_pr = s(get(w, "kind")) == "github_pr";
            let repo = get(&data, &format!("r{n}"));
            let node = get(repo, if is_pr { "pullRequest" } else { "issue" });
            let repo_name = s(get(w, "repo"));
            let label = format!("{} {} {}", cap(repo_name.split('/').nth(1).expect("owner/name")), if is_pr { "PR" } else { "issue" }, get(w, "number"));
            if !truthy(node) {
                errors.push(format!("GitHub: {repo_name}#{} not found", get(w, "number")));
                continue;
            }
            let prev = old.get(key.as_str());
            let mut seen: Vec<Value> = match prev {
                Some(p) => list(get(p, "seen")).to_vec(),
                // fallback: a first look at a pull request has no earlier seen list
                None => vec![],
            };
            let mut snap = json!({"state": get(node, "state"), "decision": get(node, "reviewDecision"), "ci": match prev { Some(p) => get(p, "ci").clone(), None => Value::Null }});
            let roll = get(get(super::jv::first(get(get(node, "commits"), "nodes")), "commit"), "statusCheckRollup");
            if SETTLED_CI.contains(&s(get(roll, "state"))) {
                snap["ci"] = get(roll, "state").clone();
            }
            let mut found: Vec<(&Value, &str, &Value)> = vec![];
            for c in list(get(get(node, "comments"), "nodes")) {
                found.push((get(c, "id"), "comment", c));
            }
            for r in list(get(get(node, "reviews"), "nodes")) {
                found.push((get(r, "id"), "review", r));
            }
            for t in list(get(get(node, "reviewThreads"), "nodes")) {
                for c in list(get(get(t, "comments"), "nodes")) {
                    found.push((get(c, "id"), "comment", c));
                }
            }
            let src = Src { key, url: s(get(w, "url")), slugs: get(w, "slugs") };
            for (cid, kind, c) in found {
                if !truthy(cid) || seen.contains(cid) {
                    continue;
                }
                seen.push(cid.clone());
                let login = match s(get(get(c, "author"), "login")) {
                    "" => "someone",
                    l => l,
                };
                if prev.is_none() || login.to_lowercase() == me || (kind == "review" && s(get(c, "state")) == "PENDING") {
                    continue;
                }
                let body = snippet(s(get(c, "body")), 140);
                let what = if body.is_empty() { s(get(c, "state")).replace('_', " ").to_lowercase() } else { body };
                events.push(event(&src, &format!("c:{}", s(cid)), now, kind, &label, &format!("New {kind} by {login}: {}", snippet(&what, 140))));
            }
            let keep = seen.len().saturating_sub(400);
            snap["seen"] = Value::Array(seen[keep..].to_vec());
            if let Some(prev) = prev {
                let noun = if is_pr { "Pull request" } else { "Issue" };
                if snap["state"] != *get(prev, "state") {
                    let word = match s(&snap["state"]) {
                        "MERGED" => "merged".to_string(),
                        "CLOSED" => "closed".into(),
                        "OPEN" => "reopened".into(),
                        o => o.to_lowercase(),
                    };
                    events.push(event(&src, &format!("s:{}>{}:{}", py_s(get(prev, "state")), py_s(&snap["state"]), now as i64), now, "status", &label, &format!("{noun} {word}")));
                }
                if is_pr {
                    if snap["decision"] != *get(prev, "decision") {
                        let d = match &snap["decision"] {
                            Value::Null => "none".to_string(),
                            v => s(v).replace('_', " ").to_lowercase(),
                        };
                        events.push(event(&src, &format!("d:{}>{}:{}", py_s(get(prev, "decision")), py_s(&snap["decision"]), now as i64), now, "review", &label, &format!("Review decision: {d}")));
                    }
                    if snap["ci"] != *get(prev, "ci") && truthy(&snap["ci"]) {
                        let word = match s(&snap["ci"]) {
                            "SUCCESS" => "passed",
                            "FAILURE" => "failed",
                            "ERROR" => "errored",
                            o => return Err(format!("unknown CI state {o:?}")),
                        };
                        events.push(event(&src, &format!("ci:{}>{}:{}", py_s(get(prev, "ci")), py_s(&snap["ci"]), now as i64), now, "ci", &label, &format!("CI {word}")));
                    }
                }
            }
            snaps.insert((*key).clone(), snap);
        }
        Ok((snaps, events, errors))
    }

    // -- Bugzilla
    fn bugzilla(&self, items: &Map<String, Value>, old: &Value, now: f64) -> Result<Parts, String> {
        let (mut snaps, mut events, mut errors) = (Map::new(), vec![], vec![]);
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"^(.*/)show_bug\.cgi").expect("static pattern"));
        let mut bases: Vec<(String, Vec<(&String, &Value)>)> = vec![];
        for (key, w) in items {
            if let Some(m) = re.captures(s(get(w, "url"))) {
                match bases.iter_mut().find(|(b, _)| *b == m[1]) {
                    Some(e) => e.1.push((key, w)),
                    None => bases.push((m[1].to_string(), vec![(key, w)])),
                }
            }
        }
        for (base, group) in bases {
            let name = base.split("://").nth(1).and_then(|r| r.split('/').next()).map(String::from).filter(|h| !h.is_empty());
            let name = match name {
                // urlsplit().hostname: no user part, no port, lower case
                Some(n) => n.rsplit('@').next().expect("one piece").split(':').next().expect("one piece").to_lowercase(),
                None => "Bugzilla".into(),
            };
            let keep_old = |snaps: &mut Map<String, Value>| {
                for (k, _) in &group {
                    if let Some(o) = old.get(k.as_str()) {
                        snaps.insert((*k).clone(), o.clone());
                    }
                }
            };
            let go = || -> Result<Read<'_>, String> {
                let ids: Vec<String> = group.iter().map(|(_, w)| get(w, "number").to_string()).collect();
                let text = self.http_get(&format!("{base}buglist.cgi?bug_id={}&ctype=csv&columnlist=bug_status,resolution,changeddate", ids.join(",")))?;
                let mut rd = csv::ReaderBuilder::new().flexible(true).from_reader(text.trim_start_matches('\u{feff}').as_bytes());
                let head: Vec<String> = rd.headers().map_err(|e| e.to_string())?.iter().map(|h| h.trim().to_lowercase()).collect();
                let mut rows: Vec<Vec<String>> = vec![];
                for r in rd.records() {
                    rows.push(r.map_err(|e| e.to_string())?.iter().map(|x| x.trim().to_string()).collect());
                }
                if rows.is_empty() || !head.iter().any(|h| h == "bug_id") {
                    return Err("unexpected reply".into());
                }
                let col = |row: &Vec<String>, n: &str| head.iter().position(|h| h == n).and_then(|i| row.get(i)).cloned();
                let mut changed = BTreeMap::new();
                for r in &rows {
                    if let Some(id) = col(r, "bug_id") {
                        // fallback: a row without a change date reads as empty, which differs from any recorded date
                        changed.insert(id, col(r, "changeddate").unwrap_or_default());
                    }
                }
                let want: Vec<&(&String, &Value)> = group.iter().filter(|(k, w)| {
                    let num = get(w, "number").to_string();
                    old.get(k.as_str()).is_none() || !changed.contains_key(&num) || Some(&changed[&num]) != old[k.as_str()].get("changeddate").and_then(Value::as_str).map(String::from).as_ref()
                }).collect();
                if want.is_empty() {
                    return Ok((changed, want, Elem::default()));
                }
                let q: Vec<String> = want.iter().map(|(_, w)| format!("id={}", get(w, "number"))).collect();
                let root = parse_xml(&self.http_get(&format!("{base}show_bug.cgi?ctype=xml&{}", q.join("&")))?)?;
                Ok((changed, want, root))
            };
            let (changed, want, root) = match go() {
                Ok(x) => x,
                Err(e) => {
                    errors.push(format!("{name}: {}", cut(super::jv::last_line(&e, "error", 120).as_str(), 120)));
                    keep_old(&mut snaps);
                    continue;
                }
            };
            for (k, _) in &group {
                if !want.iter().any(|(wk, _)| wk == k) {
                    if let Some(o) = old.get(k.as_str()) {
                        snaps.insert((*k).clone(), o.clone());
                    }
                }
            }
            if want.is_empty() {
                continue;
            }
            for (k, w) in want.iter().map(|x| **x) {
                let number = int(get(w, "number")).expect("a watch item has a number");
                let b = root.all("bug").find(|b| b.findtext("bug_id") == number.to_string());
                let Some(b) = b.filter(|b| b.attr("error").is_none()) else {
                    errors.push(format!("{name}: bug {number} not readable"));
                    if let Some(o) = old.get(k.as_str()) {
                        snaps.insert(k.clone(), o.clone());
                    }
                    continue;
                };
                let reporter = b.findtext("reporter").to_lowercase();
                let (mut ids_seen, mut new_comments): (Vec<String>, Vec<Comment>) = (vec![], vec![]);
                for c in b.all("long_desc") {
                    if c.attr("isprivate") == Some("1") {
                        continue;
                    }
                    let cid = match c.findtext("commentid") {
                        t if t.is_empty() => format!("n{}", ids_seen.len()),
                        t => t,
                    };
                    ids_seen.push(cid.clone());
                    let who = c.find("who");
                    let email = match who {
                        Some(w) => w.text.trim().to_lowercase(),
                        // fallback: a comment with no author element has an empty address, as Python
                        None => String::new(),
                    };
                    let disp = match who.and_then(|w| w.attr("name")) {
                        Some(n) => n.trim().to_string(),
                        // fallback: a comment with no author name has an empty name, which shows as someone
                        None => String::new(),
                    };
                    new_comments.push((cid, email == reporter, if disp.is_empty() || disp.contains('@') { "someone".into() } else { disp }, snippet(&c.findtext("thetext"), 140)));
                }
                let delta = b.findtext("delta_ts");
                let snap = json!({"changeddate": match changed.get(&number.to_string()) { Some(c) if !c.is_empty() => c.clone(), _ => delta },
                    "status": b.findtext("bug_status"), "resolution": b.findtext("resolution"), "comments": ids_seen});
                if let Some(prev) = old.get(k.as_str()) {
                    let label = bz_label(&base, number);
                    for (cid, by_rep, disp, body) in &new_comments {
                        if !list(get(prev, "comments")).iter().any(|x| s(x) == cid) && !by_rep {
                            events.push(event(&Src { key: k, url: s(get(w, "url")), slugs: get(w, "slugs") }, &format!("c:{cid}"), now, "comment", &label, &format!("New comment by {disp}: {body}")));
                        }
                    }
                    let was = (s(get(prev, "status")).to_string(), s(get(prev, "resolution")).to_string());
                    let nowv = (s(&snap["status"]).to_string(), s(&snap["resolution"]).to_string());
                    if was != nowv {
                        events.push(event(&Src { key: k, url: s(get(w, "url")), slugs: get(w, "slugs") }, &format!("s:{} {}>{} {}:{}", was.0, was.1, nowv.0, nowv.1, now as i64), now, "status", &label,
                            &format!("Status changed from {} to {}", format!("{} {}", was.0, was.1).trim(), format!("{} {}", nowv.0, nowv.1).trim())));
                    }
                }
                snaps.insert(k.clone(), snap);
            }
        }
        Ok((snaps, events, errors))
    }

    /// One poll; returns (watched, new events, errors). Err (after recording it) when the ledger cannot be read.
    pub fn poll(&self, now: f64, agents: &[Value]) -> Result<(usize, usize, Vec<String>, String), String> {
        let (watch, line_errors) = match (self.watchlist)() {
            Ok(w) => w,
            Err(e) => {
                let msg = super::jv::last_line(&e, "cannot read the ledger", 160);
                let m = msg.clone();
                self.update(|d| {
                    let watched = match get(get(d, "last"), "watched") {
                        v if truthy(v) => v.clone(),
                        _ => json!(0),
                    };
                    d["last"] = json!({"t": now as i64, "ok": false, "errors": [m], "watched": watched});
                })?;
                return Err(msg);
            }
        };
        let items: Map<String, Value> = watch.into_iter().map(|w| (format!("{}:{}:{}", s(get(&w, "kind")), s(get(&w, "repo")), get(&w, "number")), w)).collect();
        let doc0 = match self.read()? {
            Some(d) => d,
            None => json!({}),
        };
        let old = get(&doc0, "items").clone();
        let bz0 = get(&doc0, "bz").clone();
        let prev_t = num(get(get(&doc0, "last"), "t"));
        let bz_due = match num(get(&bz0, "t")) {
            Some(t) => !(0.0..BZ_EVERY_S).contains(&(now - t)),
            None => true,
        };
        let (mut snaps, mut events, mut errors, mut bz_errors) = (Map::new(), vec![], line_errors, vec![]);
        *self.retries.lock().expect("retries lock") = 1;
        for label in ["GitHub", "Bugzilla"] {
            let kinds: &[&str] = if label == "GitHub" { &["github_issue", "github_pr"] } else { &["bugzilla"] };
            let part: Map<String, Value> = items.iter().filter(|(_, w)| kinds.contains(&s(get(w, "kind")))).map(|(k, w)| (k.clone(), w.clone())).collect();
            if label == "Bugzilla" && !bz_due {
                // read within the hour: keep its snapshots and its errors
                for k in part.keys() {
                    if let Some(o) = old.get(k.as_str()) {
                        snaps.insert(k.clone(), o.clone());
                    }
                }
                errors.extend(list(get(&bz0, "errors")).iter().map(|e| s(e).to_string()));
                continue;
            }
            let r = if label == "GitHub" { self.github(&part, &old, now) } else { self.bugzilla(&part, &old, now) };
            let err = match r {
                Ok((sn, ev, er)) => {
                    snaps.extend(sn);
                    events.extend(ev);
                    er
                }
                Err(ex) => {
                    for k in part.keys() {
                        if let Some(o) = old.get(k.as_str()) {
                            snaps.insert(k.clone(), o.clone());
                        }
                    }
                    vec![format!("{label}: {}", super::jv::last_line(&ex, "error", 160))]
                }
            };
            errors.extend(err.clone());
            if label == "Bugzilla" {
                bz_errors = err;
            }
        }
        let n_items = items.len();
        let errs = errors.clone();
        let new = self.update(move |doc| {
            doc["items"] = Value::Object(snaps);
            let have: Vec<String> = list(get(doc, "news")).iter().map(|n| s(get(n, "id")).to_string()).collect();
            let fresh: Vec<Value> = events.into_iter().filter(|e| !have.contains(&s(get(e, "id")).to_string())).collect();
            let n = fresh.len();
            let mut news: Vec<Value> = list(get(doc, "news")).to_vec();
            news.extend(fresh);
            let cut_at = news.len().saturating_sub(NEWS_MAX);
            doc["news"] = Value::Array(news[cut_at..].to_vec());
            doc["last"] = json!({"t": now as i64, "ok": errs.is_empty(), "errors": errs, "watched": n_items});
            if bz_due {
                doc["bz"] = json!({"t": now as i64, "errors": bz_errors});
            }
            n
        })?;
        let woke = self.wake(new, now, prev_t, agents);
        Ok((n_items, new, errors, woke))
    }

    // -- the wake-up
    /// `{"on", "session"}` from `upstream_wake.json`; no file: off, to the configured session. A file that is not an object is an error.
    pub fn wake_config(&self) -> Result<(bool, Option<String>), String> {
        let d = match std::fs::read_to_string(&self.wake_file) {
            Ok(t) => serde_json::from_str::<Value>(&t).map_err(|e| format!("{} is not valid JSON: {e}", self.wake_file.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(format!("cannot read {}: {e}", self.wake_file.display())),
        };
        if !d.is_object() {
            return Err("upstream_wake.json is not a JSON object".into());
        }
        let session = match s(get(&d, "session")) {
            "" => self.default_session.clone(),
            x => Some(x.to_string()),
        };
        Ok((get(&d, "on") == &json!(true), session))
    }

    /// (the open session with this id, None) or (None, why not). The title comes from the dashboard's session list.
    pub fn wake_target<'a>(agents: &'a [Value], session: Option<&str>) -> Result<&'a Value, String> {
        let Some(session) = session else { return Err("no wake-up session is set (upstream_wake_session)".into()) };
        let ags: Vec<&Value> = agents.iter().filter(|a| a.is_object() && s(get(a, "id")) == session && truthy(get(a, "name"))).collect();
        let live: Vec<&Value> = ags.iter().filter(|a| !truthy(get(a, "closed"))).cloned().collect();
        let Some(first) = live.first() else {
            return Err(if ags.is_empty() { "the session is not in the dashboard's list" } else { "the session is not open" }.into());
        };
        if s(get(first, "name")).contains('|') {
            return Err("the session's title contains a | sign".into());
        }
        Ok(first)
    }

    fn wake_text(n: i64, since: f64) -> String {
        let hhmm = crate::core::when::format_in(since, &crate::core::when::local_zone(), "%H:%M").expect("a time formats");
        format!("Upstream watcher: {n} news item(s) since {hhmm}. Run your upstream check.")
    }

    /// Adds `new` news items to the unsent count and, when any are unsent, sends ONE message to the wake-up session. A failed send
    /// keeps the count, so the next poll sends again. Never fails; returns what happened, for the log.
    fn wake(&self, new: usize, now: f64, prev_t: Option<f64>, agents: &[Value]) -> String {
        let (on, session) = match self.wake_config() {
            Ok(c) => c,
            Err(e) => return format!("wake-up config unreadable: {e}"),
        };
        let added = self.update(|doc| {
            if !on {
                doc.as_object_mut().expect("the document is an object").remove("wake"); // off: nothing is kept for later
                return None;
            }
            let mut w = get(doc, "wake").clone();
            if !w.is_object() {
                w = json!({});
            }
            let pending = int0(get(&w, "pending")).max(0) + new as i64;
            w["pending"] = json!(pending);
            if pending != 0 && !truthy(get(&w, "since")) {
                w["since"] = json!(match prev_t {
                    Some(t) => t,
                    None => now,
                } as i64);
            }
            doc["wake"] = w.clone();
            Some(w)
        });
        let w = match added {
            Ok(w) => w,
            Err(e) => return format!("wake-up not recorded: {e}"),
        };
        let Some(w) = w else { return "wake-up off".into() };
        let n = int(get(&w, "pending")).expect("set above");
        if n == 0 {
            return "nothing new to wake for".into();
        }
        let since = num(get(&w, "since")).expect("set above");
        let why = match Self::wake_target(agents, session.as_deref()) {
            Ok(a) => self.courier.nudge(a, &Self::wake_text(n, since), "upstream wake").err(),
            Err(w) => Some(w),
        };
        let why2 = why.clone();
        let done = self.update(move |doc| {
            let mut d = get(doc, "wake").clone();
            if !d.is_object() {
                d = json!({});
            }
            match why2 {
                Some(w) => d["error"] = json!(w),
                None => {
                    let left = (int0(get(&d, "pending")) - n).max(0);
                    d["pending"] = json!(left);
                    d["sent_t"] = json!(now as i64);
                    d["error"] = Value::Null;
                    if left == 0 {
                        d["since"] = Value::Null;
                    }
                }
            }
            doc["wake"] = d;
        });
        if let Err(e) = done {
            return format!("wake-up result not recorded: {e}");
        }
        match why {
            Some(w) => format!("wake-up not sent: {w}"),
            None => format!("wake-up sent ({n})"),
        }
    }

    /// The "Check now" button: (code, answer) after one poll, run at once. One at a time.
    pub fn check_now(&self, now: f64, agents: &[Value]) -> (u16, Value) {
        let g = self.poll_lock.try_lock();
        // fallback: a check that is already running is answered 409, not waited for
        if g.is_err() {
            return (409, json!({"ok": false, "why": "A check is already running."}));
        }
        match self.poll(now, agents) {
            Ok((watched, new, errors, _)) => (200, json!({"ok": true, "watched": watched, "new": new, "errors": errors})),
            Err(e) => (502, json!({"ok": false, "why": e})),
        }
    }

    /// Unread news items, oldest first.
    pub fn unread(&self) -> Result<Vec<Value>, String> {
        let doc = match self.read()? {
            Some(d) => d,
            None => json!({}),
        };
        Ok(list(get(&doc, "news")).iter().filter(|n| n.is_object() && !truthy(get(n, "read"))).cloned().collect())
    }

    /// The "Tell the PR manager" button (core of POST /api/upstream/tell, after the page-token check): (code, answer).
    pub fn tell(&self, agents: &[Value], now: f64, last_tell: &Mutex<Option<f64>>) -> (u16, Value) {
        let news = match self.unread() {
            Ok(n) => n,
            Err(e) => return (500, json!({"ok": false, "why": e})),
        };
        if news.is_empty() {
            return (409, json!({"ok": false, "why": "No unseen upstream news."}));
        }
        let (_, session) = match self.wake_config() {
            Ok(c) => c,
            Err(e) => return (500, json!({"ok": false, "why": format!("Wake-up config unreadable: {e}")})),
        };
        let a = match Self::wake_target(agents, session.as_deref()) {
            Ok(a) => a,
            Err(w) => return (409, json!({"ok": false, "why": format!("Not sent: {w}.")})),
        };
        {
            let mut t = last_tell.lock().expect("tell lock");
            if let Some(t0) = *t {
                if (0.0..TELL_GAP_S).contains(&(now - t0)) {
                    return (429, json!({"ok": false, "why": format!("Sent {} s ago. Wait {} s.", (now - t0).round_ties_even() as i64, (t0 + TELL_GAP_S - now).ceil() as i64)}));
                }
            }
            *t = Some(now);
        }
        let since = news.iter().map(|n| match num(get(n, "t")) {
            Some(t) if t != 0.0 => t,
            _ => now,
        }).fold(f64::MAX, f64::min);
        let text = Self::wake_text(news.len() as i64, since);
        let (courier, agent) = (Arc::clone(&self.courier), a.clone());
        std::thread::spawn(move || {
            if let Err(e) = courier.nudge(&agent, &text, "upstream wake") {
                eprintln!("upstream tell: not delivered: {e}");
            }
        });
        (200, json!({"ok": true, "to": get(a, "name"), "n": news.len()}))
    }
}

/// What the job_news hook adds at the start of a turn of the session titled `owner`: the unread upstream news, plus a line when the
/// last check failed or is over 12 h old. "" for any other session, without a state file, or with nothing unread and a healthy check.
pub fn turn_text(w: &UpstreamWatch, session: &str, agents: &[Value], owner: &str, now: f64) -> Result<String, String> {
    let owner = owner.trim().to_lowercase();
    if session.is_empty() || !agents.iter().any(|a| a.is_object() && s(get(a, "id")) == session && s(get(a, "name")).trim().to_lowercase() == owner) {
        return Ok(String::new());
    }
    let blk = w.block()?;
    if blk.is_null() {
        return Ok(String::new());
    }
    let mut news: Vec<&Value> = list(get(&blk, "news")).iter().collect();
    news.sort_by(|a, b| num0(get(a, "t")).total_cmp(&num0(get(b, "t"))));
    let ago = num(get(&blk, "t")).filter(|t| *t != 0.0).map(|t| ago_text(now - t));
    let mut lines: Vec<String> = vec![];
    if !news.is_empty() {
        let n = news.len();
        lines.push(format!("Upstream: {n} new {}{}. After recording each in the ledger run `job upstream news --mark`.", if n == 1 { "reply" } else { "replies" },
            // fallback: news with no check time shows no checked-ago note, as Python
            match &ago { Some(a) => format!(" (checked {a})"), None => String::new() }));
        for x in news.iter().take(10) {
            if x.get("error").is_some() {
                lines.push(format!("- {}", s(get(x, "error")))); // a damaged item, named
                continue;
            }
            lines.push(format!("- {}: {}  {}", s(get(x, "source")), cut(s(get(x, "text")), 140), s(get(x, "url"))));
        }
        if n > 10 {
            lines.push(format!("+{} more: `job upstream news`", n - 10));
        }
    }
    if get(&blk, "ok") != &json!(true) {
        let errs: Vec<&str> = list(get(&blk, "errors")).iter().map(s).collect();
        lines.push(format!("Upstream check failed {}: {}", match &ago { Some(a) => a.as_str(), None => "at an unknown time" }, if errs.is_empty() { "unknown reason".to_string() } else { errs.join("; ") }));
    } else if let Some(t) = num(get(&blk, "t")).filter(|t| *t != 0.0).filter(|t| now - t > STALE_S) {
        lines.push(format!("Upstream check is stale: last ran {}.", ago_text(now - t)));
    }
    Ok(lines.join("\n"))
}

pub fn ago_text(secs: f64) -> String {
    let secs = secs.max(0.0) as i64;
    if secs < 90 {
        "just now".into()
    } else if secs < 5400 {
        format!("{} min ago", (secs as f64 / 60.0).round_ties_even() as i64)
    } else if secs < 172800 {
        format!("{} h ago", (secs as f64 / 3600.0).round_ties_even() as i64)
    } else {
        format!("{} days ago", (secs as f64 / 86400.0).round_ties_even() as i64)
    }
}
