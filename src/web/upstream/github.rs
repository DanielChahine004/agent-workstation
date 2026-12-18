//! The GitHub poll (job.py class `GitHub`, 9346-9620): my pull requests, review requests and default-branch CI, kept in memory
//! and in `state/github.json`; the pictures of the watched pull requests in `pr_views.json`; the Seen taps in `pr_seen.json`.
//! `GhApi` is injected, so tests never call GitHub.

use super::ci::CiTriage;
use super::ghcli::GhApi;
use super::jv::{get, gh_ts, int, int0, last_line, list, num, pretty, s, truthy};
use super::pr::{self, pr_key, view_ok};
use crate::core::fallback;
use crate::core::state::{write_atomic, Mode};
use crate::web::assets::sha1_hex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const POLL_S: f64 = 180.0;
pub const FRESH_S: f64 = 60.0;
const VIEW_PAGES: usize = 3;
/// A failing picture waits 1, 2, 4 ... watcher cycles before the next try, at most about 1 h.
const BACKOFF_MAX: u64 = 3600 / POLL_S as u64;
/// "No CI checks" is said only once the newest commit is this old: checks may not have started yet.
const NO_CI_AGE_S: f64 = 600.0;
const LISTS: [&str; 3] = ["needs", "waiting", "recent"];

struct ViewFail {
    n: u64,
    next_cycle: u64,
    retry_at: i64,
    stamp: String,
}

#[derive(Default)]
struct Inner {
    login: Option<String>,
    state: Option<Value>,
    ver: Option<String>,
    /// PR key -> last mergeable (GitHub reports UNKNOWN while it recomputes).
    mergeable: HashMap<String, String>,
    attempt: f64,
    views: Map<String, Value>,
    view_err: HashMap<String, String>,
    view_fail: HashMap<String, ViewFail>,
    view_cycle: u64,
}

pub struct GitHub {
    path: PathBuf,
    views_path: PathBuf,
    seen_path: PathBuf,
    api: Arc<dyn GhApi>,
    triage: Option<Arc<CiTriage>>,
    inner: Mutex<Inner>,
}

fn read_json(path: &Path, what: &str) -> Option<Value> {
    match std::fs::read_to_string(path) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(v) => Some(v),
            Err(e) => {
                fallback::used_once(&path.display().to_string(), what, format!("{}: {e}", path.display()), "nothing cached; the next poll fills it");
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            fallback::used_once(&path.display().to_string(), what, format!("{}: {e}", path.display()), "nothing cached; the next poll fills it");
            None
        }
    }
}

/// `hashlib.sha1(json.dumps(st, sort_keys=True).encode()).hexdigest()[:12]` (job.py `GitHub._set`): sorted keys, Python's separators, ASCII.
fn ver_of(st: &Value) -> String {
    sha1_hex(&[crate::web::docs::util::py_dumps(st, true).as_bytes()])[..12].to_string()
}

fn empty_state(login: Option<&str>) -> Value {
    json!({"ok_at": null, "login": login, "needs": [], "waiting": [], "recent": [], "ci": [], "counts": {"needs": 0, "open": {}}})
}

impl GitHub {
    pub fn new(state_dir: &Path, api: Arc<dyn GhApi>, triage: Option<Arc<CiTriage>>) -> GitHub {
        let path = state_dir.join("github.json");
        let mut inner = Inner::default();
        if let Some(Value::Object(v)) = read_json(&state_dir.join("pr_views.json"), "cached pull request pictures") {
            inner.views = v.into_iter().filter(|(_, x)| view_ok(x)).collect();
        }
        if let Some(st) = read_json(&path, "cached GitHub state") {
            if st.is_object() && get(&st, "needs").is_array() {
                inner.login = match get(&st, "login") {
                    Value::String(l) => Some(l.clone()),
                    _ => None,
                };
                inner.ver = Some(ver_of(&st));
                inner.state = Some(st);
            }
        }
        GitHub { views_path: state_dir.join("pr_views.json"), seen_path: state_dir.join("pr_seen.json"), path, api, triage, inner: Mutex::new(inner) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("github lock")
    }

    /// A save that failed is said on stderr; the state in memory still changes, as Python's does.
    fn set_logged(&self, g: &mut Inner, st: Value) {
        g.ver = Some(ver_of(&st));
        if let Err(e) = write_atomic(&self.path, pretty(&st).as_bytes(), Mode::Secret) {
            eprintln!("github: cannot save cache: {e}");
        }
        g.state = Some(st);
    }

    pub fn snapshot(&self) -> (Option<String>, Option<Value>) {
        let g = self.lock();
        (g.ver.clone(), g.state.clone())
    }

    pub fn attempt(&self) -> f64 {
        self.lock().attempt
    }

    pub fn login(&self) -> Option<String> {
        self.lock().login.clone()
    }

    fn seen_read(&self) -> Result<Map<String, Value>, String> {
        match read_json(&self.seen_path, "the Seen taps") {
            Some(Value::Object(m)) => Ok(m.into_iter().filter(|(_, v)| num(v).is_some()).collect()),
            _ => Ok(Map::new()),
        }
    }

    /// The Seen tap on a PR flagged for a new comment: (200, "ok"), (404, ...) for an unknown PR, (409, ...) when the PR's reason is
    /// not a new comment. Stores the tap time (not earlier than the newest comment) and moves the PR to waiting at once; the next
    /// poll recomputes it. Nothing is sent to GitHub.
    pub fn mark_seen(&self, repo: &str, number: i64, now: f64) -> (u16, String) {
        let key = format!("{repo}#{number}");
        let mut g = self.lock();
        let st = match &g.state {
            Some(s) => s.clone(),
            None => json!({}),
        };
        let mut hit = None; // (list, index) of the first row flagged for a new comment
        let mut any = false;
        for l in LISTS {
            for (n, i) in list(get(&st, l)).iter().enumerate() {
                if pr_key(i) == key {
                    any = true;
                    if hit.is_none() && s(get(i, "reason")) == "comments" {
                        hit = Some((l, n));
                    }
                }
            }
        }
        if !any {
            return (404, "no such pull request".into());
        }
        let Some((l, n)) = hit else { return (409, "the pull request is not flagged for a new comment".into()) };
        let it = list(get(&st, l))[n].clone();
        let mut seen = match self.seen_read() {
            Ok(s) => s,
            Err(e) => return (500, format!("could not save: {e}")),
        };
        let newest = num(get(&it, "newest")).filter(|x| *x != 0.0);
        seen.insert(key, json!(match newest {
            Some(nw) => now.max(nw),
            None => now,
        }));
        if let Err(e) = write_atomic(&self.seen_path, pretty(&Value::Object(seen)).as_bytes(), Mode::Secret) {
            return (500, format!("could not save: {e}"));
        }
        let mut st2 = st.clone();
        if l == "needs" {
            st2["needs"] = Value::Array(list(get(&st, "needs")).iter().enumerate().filter(|(i, _)| *i != n).map(|(_, x)| x.clone()).collect());
        }
        let mut moved = it.clone();
        moved["status"] = json!("Waiting for review");
        moved["rank"] = json!(1);
        moved["reason"] = json!("waiting");
        moved.as_object_mut().expect("an item is an object").remove("newest");
        let mut waiting: Vec<Value> = list(get(&st, "waiting")).to_vec();
        waiting.push(moved);
        waiting.sort_by_key(|i| -int0(get(i, "updated")));
        st2["waiting"] = Value::Array(waiting);
        let needs_n = list(get(&st2, "needs")).len();
        let mut counts = get(&st, "counts").clone();
        if let Value::Object(c) = &mut counts {
            c.insert("needs".into(), json!(needs_n));
        } else {
            counts = json!({"needs": needs_n});
        }
        st2["counts"] = counts;
        self.set_logged(&mut g, st2);
        (200, "ok".into())
    }

    fn build(&self, g: &mut Inner, d: &Value, r: &Value, me: &str, now: f64) -> Result<Value, String> {
        let raw: Vec<Value> = match get(get(d, "open"), "nodes") {
            Value::Array(a) => a.iter().filter(|n| truthy(n)).cloned().collect(),
            _ => vec![],
        };
        let seen = self.seen_read()?;
        let mut raw = raw;
        for p in raw.iter_mut() {
            let k = format!("{}#{}", s(get(get(p, "repository"), "nameWithOwner")), super::jv::py_id(get(p, "number")));
            if s(get(p, "mergeable")) == "UNKNOWN" && g.mergeable.get(&k).map(String::as_str) == Some("CONFLICTING") {
                p["mergeable"] = json!("CONFLICTING");
            }
            g.mergeable.insert(k, s(get(p, "mergeable")).to_string());
        }
        let nodes_of = |v: &Value| -> Vec<Value> {
            match get(v, "nodes") {
                Value::Array(a) => a.iter().filter(|n| truthy(n)).cloned().collect(),
                _ => vec![],
            }
        };
        let items: Vec<Value> = raw.iter().map(|p| {
            let k = format!("{}#{}", s(get(get(p, "repository"), "nameWithOwner")), super::jv::py_id(get(p, "number")));
            // fallback: a PR never tapped Seen has no Seen time, which reads as 0
            let seen_t = seen.get(&k).and_then(Value::as_f64).unwrap_or(0.0);
            pr::pr_item(p, me, now, seen_t)
        }).collect();
        let by_new = |mut l: Vec<Value>| {
            l.sort_by_key(|i| -int0(get(i, "updated")));
            l
        };
        let rank = |i: &Value, r: i64| int(get(i, "rank")) == Some(r);
        let mut needs: Vec<Value> = items.iter().filter(|i| rank(i, 0)).cloned().collect();
        needs.extend(nodes_of(get(d, "requested")).iter().map(pr::requested_item));
        let needs = by_new(needs);
        let waiting = by_new(items.iter().filter(|i| rank(i, 1)).cloned().collect());
        let recent = by_new(nodes_of(get(d, "recent")).iter().map(|p| pr::pr_item(p, me, now, 0.0))
            .filter(|i| now - int0(get(i, "updated")) as f64 <= pr::RECENT_DAYS * 86400.0).collect());
        let mut up: Vec<(String, i64)> = vec![];
        for i in &items {
            if !s(get(i, "repo")).split('/').next().expect("one piece").eq_ignore_ascii_case(me) {
                let lab = s(get(i, "repo_label")).to_string();
                match up.iter_mut().find(|(k, _)| *k == lab) {
                    Some(e) => e.1 += 1,
                    None => up.push((lab, 1)),
                }
            }
        }
        up.sort_by_key(|(_, n)| -*n);
        let repos: Vec<Value> = nodes_of(get(get(r, "viewer"), "repositories")).into_iter()
            .filter(|x| !truthy(get(x, "isArchived")) && now - gh_ts(get(x, "pushedAt")) <= 30.0 * 86400.0).take(15).collect();
        let mut ci: Vec<Value> = repos.iter().filter_map(pr::ci_item).collect();
        ci.sort_by_key(|c| (int0(get(c, "rank")), -int0(get(c, "updated"))));
        let open: Map<String, Value> = up.into_iter().map(|(k, n)| (k, json!(n))).collect();
        Ok(json!({"checked": now as i64, "ok_at": now as i64, "error": null, "login": me, "needs": needs, "waiting": waiting, "recent": recent,
            "ci": ci, "counts": {"needs": needs.len(), "open": open}}))
    }

    /// One poll; true when GitHub answered. A failed poll keeps the last good data and records the reason.
    pub fn poll(&self, now: f64) -> bool {
        self.lock().attempt = now;
        match self.poll_inner(now) {
            Ok(st) => {
                let own: Vec<Value> = [get(&st, "needs"), get(&st, "waiting")].iter().flat_map(|l| list(l).iter())
                    .filter(|i| s(get(i, "reason")) != "review_requested").cloned().collect();
                let login = s(get(&st, "login")).to_string();
                if let Some(t) = &self.triage {
                    if !login.is_empty() {
                        t.check(&own, &login);
                    }
                }
                true
            }
            Err(msg) => {
                let mut g = self.lock();
                let mut base = match &g.state {
                    Some(s) => s.clone(),
                    None => empty_state(g.login.as_deref()),
                };
                base["error"] = json!(msg);
                base["checked"] = json!(now as i64);
                self.set_logged(&mut g, base);
                eprintln!("github: poll failed: {msg}");
                false
            }
        }
    }

    fn poll_inner(&self, now: f64) -> Result<Value, String> {
        let login = match self.login() {
            Some(l) if !l.is_empty() => l,
            _ => {
                let d = self.api.graphql("query { viewer { login } }")?;
                let me = s(get(get(&d, "viewer"), "login")).to_string();
                if me.is_empty() || me.len() > 39 || !me.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
                    return Err("could not read the GitHub login".into());
                }
                self.lock().login = Some(me.clone());
                me
            }
        };
        let since = crate::core::when::format_in(now - pr::RECENT_DAYS * 86400.0, &jiff::tz::TimeZone::UTC, "%Y-%m-%d").map_err(|e| e.to_string())?;
        let d = self.api.graphql(&pr::query_prs(&login, &since))?;
        let r = self.api.graphql(pr::QUERY_REPOS)?;
        let mut g = self.lock();
        let st = self.build(&mut g, &d, &r, &login, now)?;
        // the rows keep their no-CI finding: one version change per poll, no flicker
        let st = match self.no_ci_state(&g, &st, now) {
            Some(x) => x,
            None => st,
        };
        let mut st = st;
        st["login"] = json!(login);
        self.set_logged(&mut g, st.clone());
        Ok(st)
    }

    fn cached<'a>(g: &'a Inner, k: &str) -> Option<&'a Value> {
        g.views.get(k).filter(|v| view_ok(v))
    }

    /// `st` with each list row's no-CI flag taken from its picture (shown only once the newest commit is NO_CI_AGE_S old), or None
    /// when no row changes.
    fn no_ci_state(&self, g: &Inner, st: &Value, now: f64) -> Option<Value> {
        let mut out = st.clone();
        let mut hit = false;
        for l in LISTS {
            let Value::Array(rows) = get(st, l) else { continue };
            let mut new_rows = vec![];
            for i in rows {
                let v = Self::cached(g, &pr_key(i));
                let want = match v {
                    Some(v) => truthy(get(v, "no_ci")) && num(get(v, "head_t")).is_some_and(|h| now - h >= NO_CI_AGE_S),
                    None => false,
                };
                let mut i = i.clone();
                if want != truthy(get(&i, "no_ci")) {
                    hit = true;
                    if want {
                        i["no_ci"] = json!(true);
                    } else {
                        i.as_object_mut().expect("a row is an object").remove("no_ci");
                    }
                }
                new_rows.push(i);
            }
            out[l] = Value::Array(new_rows);
        }
        if hit {
            Some(out)
        } else {
            None
        }
    }

    fn sync_no_ci(&self, g: &mut Inner, now: f64) {
        let Some(st) = g.state.clone() else { return };
        if let Some(x) = self.no_ci_state(g, &st, now) {
            self.set_logged(g, x);
        }
    }

    /// The pull requests that have a picture: mine, open first, then the recently merged or closed ones, as the poll lists them;
    /// not review requests.
    fn view_watch(g: &Inner) -> Vec<Value> {
        // fallback: no GitHub reading yet has nothing to watch, as Python
        let Some(st) = &g.state else { return vec![] };
        LISTS.iter().flat_map(|k| list(get(st, k)).iter()).filter(|i| truthy(get(i, "stamp")) && s(get(i, "reason")) != "review_requested").cloned().collect()
    }

    fn fetch_view(&self, item: &Value, now: f64, login: &str, old: &Value) -> Result<Value, String> {
        let repo = s(get(item, "repo"));
        let ok = match repo.split_once('/') {
            Some((a, b)) => [a, b].iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-')),
            None => false,
        };
        if !ok {
            return Err("bad repository name".into());
        }
        let number = int(get(item, "number")).ok_or("the item has no pull request number")?;
        let data = self.api.graphql(&pr::view_query(repo, number)?)?;
        let mut files: Vec<Value> = vec![];
        for page in 1..=VIEW_PAGES {
            let got = self.api.rest_list(&format!("repos/{repo}/pulls/{number}/files?per_page=100&page={page}"))?;
            let n = list(&got).len();
            files.extend(list(&got).iter().cloned());
            if n < 100 {
                break;
            }
        }
        let mut v = pr::view_build(&data, login, &files, now, old)?;
        v["asked"] = get(item, "stamp").clone();
        Ok(v)
    }

    /// Fetch again the picture of each watched pull request whose stamp differs from the one its cached picture was made for, at most
    /// `cap` per call; an unchanged pull request costs no call. Returns how many pictures were fetched.
    pub fn refresh_views(&self, now: f64, cap: usize) -> usize {
        let (items, known, login) = {
            let mut g = self.lock();
            g.view_cycle += 1;
            (Self::view_watch(&g), g.state.is_some(), g.login.clone())
        };
        // fallback: no login yet reads as empty; a picture of one's own review marks then shows nobody as "you"
        let login = login.unwrap_or_default();
        let keys: Vec<String> = items.iter().map(pr_key).collect();
        let mut due: Vec<(bool, Value)> = {
            let g = self.lock();
            let failed = |i: &Value| g.view_fail.get(&pr_key(i)).is_some_and(|f| f.stamp == s(get(i, "stamp")));
            items.iter().filter(|i| {
                let asked = Self::cached(&g, &pr_key(i)).map(|v| s(get(v, "asked")).to_string());
                asked.as_deref() != Some(s(get(i, "stamp"))) && (!failed(i) || g.view_fail[&pr_key(i)].next_cycle <= g.view_cycle)
            }).map(|i| (failed(i), i.clone())).collect()
        };
        due.sort_by_key(|(f, _)| *f); // stable: the order of the list, failed ones last
        let (mut n, mut changed) = (0, false);
        for (was_failed, i) in due.into_iter().take(cap) {
            let k = pr_key(&i);
            let old = {
                let g = self.lock();
                match Self::cached(&g, &k) {
                    Some(v) => v.clone(),
                    None => Value::Null,
                }
            };
            match self.fetch_view(&i, now, &login, &old) {
                Err(e) => {
                    let msg = last_line(&e, "picture failed", 160);
                    let mut g = self.lock();
                    let nf = if was_failed { g.view_fail[&k].n } else { 0 } + 1;
                    let wait = BACKOFF_MAX.min(1u64 << (nf - 1).min(30));
                    let cycle = g.view_cycle;
                    g.view_fail.insert(k.clone(), ViewFail { n: nf, next_cycle: cycle + wait + 1, retry_at: (now + (wait + 1) as f64 * POLL_S) as i64, stamp: s(get(&i, "stamp")).to_string() });
                    eprintln!("github: picture of {k} failed: {msg}");
                    g.view_err.insert(k, msg);
                }
                Ok(v) => {
                    let mut g = self.lock();
                    g.view_err.remove(&k);
                    g.view_fail.remove(&k);
                    g.views.insert(k, v);
                    n += 1;
                    changed = true;
                }
            }
        }
        let mut g = self.lock();
        if known {
            let drop: Vec<String> = g.views.keys().filter(|k| !keys.contains(k)).cloned().collect();
            for k in drop {
                g.views.remove(&k);
                changed = true;
            }
            g.view_fail.retain(|k, _| keys.contains(k));
            self.sync_no_ci(&mut g, now);
        }
        if changed {
            let text = pretty(&Value::Object(g.views.clone()));
            if let Err(e) = write_atomic(&self.views_path, text.as_bytes(), Mode::Secret) {
                eprintln!("github: cannot save pictures: {e}");
            }
        }
        n
    }

    /// The picture for GET /api/pr-view: None for a pull request that is not watched, else the cached picture, or `{"loading": true}`
    /// before the first fetch. Reads memory only; never calls GitHub.
    pub fn view(&self, repo: &str, number: i64) -> Option<Value> {
        let g = self.lock();
        let want = format!("{repo}#{number}").to_lowercase();
        let item = Self::view_watch(&g).into_iter().find(|i| pr_key(i).to_lowercase() == want)?;
        let k = pr_key(&item);
        let mut err = Map::new();
        err.insert("error".into(), match g.view_err.get(&k) {
            Some(e) => json!(e),
            None => Value::Null,
        });
        if let Some(f) = g.view_fail.get(&k) {
            err.insert("retry_at".into(), json!(f.retry_at));
        }
        Some(match Self::cached(&g, &k) {
            None => {
                let mut m = err;
                m.extend([("loading".into(), json!(true)), ("stamp".into(), get(&item, "stamp").clone()), ("repo".into(), get(&item, "repo").clone()), ("number".into(), get(&item, "number").clone())]);
                Value::Object(m)
            }
            Some(v) => {
                let mut m = v.as_object().expect("a cached picture is an object").clone();
                m.extend([("repo".into(), get(&item, "repo").clone()), ("number".into(), get(&item, "number").clone()), ("current".into(), get(&item, "stamp").clone())]);
                m.extend(err);
                Value::Object(m)
            }
        })
    }
}

#[cfg(test)]
mod ver_tests {
    use super::*;

    #[test]
    fn the_github_version_hashes_the_sorted_python_text() {
        // expected from Python: hashlib.sha1(json.dumps(st, sort_keys=True).encode()).hexdigest()[:12] on this state
        let st = json!({"login": "caf\u{e9}", "needs": [], "b": 1.5, "a": {"z": 1, "y": [1, 2]}, "ok_at": null});
        assert_eq!(ver_of(&st), "310726f26e88");
    }
}
