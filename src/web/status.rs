//! `GET /api/status`: the whole dashboard state, built at most once per [`BUILD_S`] and shared by every client. A request only
//! cuts that build down to what its client does not hold, and a client whose `If-None-Match` names the build gets a 304.
//! The build reads many files (the project folders, some on the Windows drive): [`refresh_loop`] makes it beside the requests
//! while someone watches, so a poll does not wait for it.

use super::http::{etag_matches, Out, Req};
use super::pyurl::py_float;
use super::sample::Sample;
use super::{assets::sha1_hex, App};
use crate::agents::status::{agents_ver, open_questions};
use crate::core::record::LIVE;
use crate::core::when;
use crate::run::diskwarn;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A build is reused this long before a request makes a new one, and the refresher starts at most one in this time.
const BUILD_S: Duration = Duration::from_secs(1);
/// While the refresher runs, a request takes its build up to this old; beyond it (the refresher stalled) it builds itself.
const MAX_AGE: Duration = Duration::from_secs(3);
/// How often the refresher looks whether a build is due.
const REFRESH_TICK: Duration = Duration::from_millis(100);
/// Parts of the status that change rarely: the page sends the version it holds (`shave`) and gets them only when they differ.
const SLOW_KEYS: [&str; 9] = ["replaced", "auto_held", "agent_collisions", "away", "nudge", "wait_pill", "waiting", "upstream", "cli_auth"];

/// One build: the whole answer, and the versions of the parts a client may already hold.
struct Built {
    v: Map<String, Value>,
    /// Without quotes, as `etag_matches` takes it.
    etag: String,
    static_key: String,
    slow_ver: String,
    made: Instant,
    /// The reading it was built from.
    sample: Arc<Sample>,
    /// [`super::voice_question::Held::stamp`] of the build: a held question that came or went makes this build old. `None` when
    /// one did so while it was built: it is not reused.
    asks: Option<u64>,
    /// The page's POSTs counted before the build started: one more since and this build is old.
    epoch: u64,
}

#[derive(Default)]
pub struct StatusCache {
    built: Mutex<Option<Arc<Built>>>,
    /// Held while building: clients that arrive together wait for one build.
    building: Mutex<()>,
    epoch: AtomicU64,
    /// When the last of the page's POSTs ended (`f64` bits, seconds since 1970): a reading taken before it does not show it.
    posted: AtomicU64,
    builds: AtomicU64,
    refreshing: std::sync::atomic::AtomicBool,
}

impl StatusCache {
    /// Something the user did on the page, now over, may have changed the status: the next request builds anew, and so does the
    /// first one after a reading taken since.
    pub fn changed(&self) {
        self.posted.store(when::now().to_bits(), Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// How many times the status was built.
    pub fn builds(&self) -> u64 {
        self.builds.load(Ordering::SeqCst)
    }

}

/// The kept build, if it still serves: no page POST and no change of the held questions since. While the refresher runs, up to
/// [`MAX_AGE`] old; without it (a server built without `serve`), only for the latest reading and up to [`BUILD_S`] old.
fn held(app: &Arc<App>) -> Option<Arc<Built>> {
    let b = app.status.built.lock().expect("status lock").clone()?;
    let fresh = if app.status.refreshing.load(Ordering::SeqCst) {
        b.made.elapsed() < MAX_AGE
    } else {
        b.made.elapsed() < BUILD_S && matches!(app.latest(), Some(Ok(s)) if Arc::ptr_eq(&s, &b.sample))
    };
    (fresh && b.epoch == app.status.epoch.load(Ordering::SeqCst) && b.asks == Some(app.voice_q.stamp()) && !misses_an_act(app, &b)).then_some(b)
}

/// Was `b` built from a reading older than the last act, while a reading taken since is there? Times in seconds since 1970.
fn predates(built_from: f64, posted: f64, latest: f64) -> bool {
    built_from < posted && latest >= posted
}

fn misses_an_act(app: &App, b: &Built) -> bool {
    let posted = f64::from_bits(app.status.posted.load(Ordering::SeqCst));
    matches!(app.latest(), Some(Ok(s)) if predates(b.sample.t, posted, s.t))
}

/// Build now and keep it. The caller holds `building`.
fn build_and_keep(app: &Arc<App>) -> Result<Arc<Built>, Out> {
    let (epoch, asks) = (app.status.epoch.load(Ordering::SeqCst), app.voice_q.stamp());
    let mut b = build(app, epoch)?;
    b.asks = (app.voice_q.stamp() == asks).then_some(asks);
    let b = Arc::new(b);
    app.status.builds.fetch_add(1, Ordering::SeqCst);
    *app.status.built.lock().expect("status lock") = Some(Arc::clone(&b));
    Ok(b)
}

/// Keep a fresh build at hand while someone watches. Never returns; `serve` runs it on a thread of its own.
pub fn refresh_loop(app: Arc<App>) {
    app.status.refreshing.store(true, Ordering::SeqCst);
    let mut said = String::new();
    loop {
        std::thread::sleep(REFRESH_TICK);
        // a failed or missing sample is the request's to report
        if !app.watched(when::now()) || !matches!(app.latest(), Some(Ok(_))) || app.status.built.lock().expect("status lock").as_ref().is_some_and(|b| b.made.elapsed() < BUILD_S && !misses_an_act(&app, b)) {
            continue;
        }
        let _one = app.status.building.lock().expect("status build lock");
        match build_and_keep(&app) {
            Ok(_) => said.clear(),
            Err(o) => {
                // each request then fails with this cause too; the log gets it once
                let why = String::from_utf8_lossy(&o.body).into_owned();
                if why != said {
                    eprintln!("job serve: status: {why}");
                    said = why;
                }
            }
        }
    }
}

fn hash12(v: &impl serde::Serialize) -> String {
    sha1_hex(&[&serde_json::to_vec(v).expect("JSON serialises")])[..12].to_string()
}

fn live(j: &Value) -> bool {
    // fallback: a record with no state is not live
    LIVE.contains(&j["state"].as_str().unwrap_or(""))
}

/// The whole answer: what no request changes.
fn build(app: &Arc<App>, epoch: u64) -> Result<Built, Out> {
    let fail = |m: String| {
        eprintln!("job serve: status: {m}");
        Out::text(500, &format!("status: {m}"))
    };
    let sample = match app.latest() {
        Some(Ok(s)) => s,
        Some(Err(e)) => return Err(Out::text(500, &format!("the latest sample failed: {e}"))),
        None => return Err(Out::text(503, "no sample yet")),
    };
    let mut v = sample.v.clone();
    // the low-disk warnings: they are items of the `waiting` list
    let disk_warned = diskwarn::raised_in(v["machine"].get("disks")).map_err(|e| Out::text(500, &e.to_string()))?;
    // away mode and the nudge: read now, so the wait seconds and the parked ages are current
    // fallback: no agents block yet means no sessions, as Python
    let agents: Vec<Value> = v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
    let (away, nudge) = super::nudge::status_blocks(app, &agents, when::now());
    v.insert("away".into(), away);
    v.insert("nudge".into(), nudge);
    app.plan.status_parts(&mut v); // `cli_auth` and `plan_usage` (stage 5, part F)
    // Finished jobs and disks rarely change: their version lets a request leave them out.
    let done: Vec<&Value> = v["jobs"].as_array().expect("jobs is a list").iter().filter(|j| !live(j)).collect();
    // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
    let disks = v["machine"].get("disks").cloned().unwrap_or(Value::Null);
    let static_key = hash12(&json!([done, disks]));
    v.insert("static".into(), json!(static_key));
    super::upstream::handlers::status_blocks(app, &mut v);
    v.insert("web_ver".into(), json!(app.assets.web_ver));
    v.insert("server_started".into(), json!(app.started));
    // the project docs: plans, Waiting items, spec checklists, chat
    app.docs.add_status(&mut v, None, None).map_err(|e| fail(e.to_string()))?;
    // the agents: the open selector questions
    let agents: Vec<Value> = v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(); // fallback: a sample with no agent list has none
    let mut open = open_questions(&agents);
    let answered = super::voice_question::add_open(app, &mut open, &agents);
    // a session whose tapped answer is on its way no longer needs the user: its card and the headline's counts say so
    if let Some(list) = v.get_mut("agents").and_then(Value::as_array_mut) {
        let n = super::voice_question::mark_answered(app, list) as i64;
        if n > 0 {
            let head = &mut v["headline"];
            let (Some(needs), Some(working)) = (head["needs_you"].as_i64(), head["working"].as_i64()) else { return Err(Out::text(500, "the sample's headline has no needs_you and working counts")) };
            head["needs_you"] = json!(needs - n);
            head["working"] = json!(working + n);
        }
    }
    // the one list of what waits on the user, and each session's share of it
    let waiting = app.docs.waiting_list(&app.ctx, &v, &disk_warned, &open).map_err(|e| fail(e.to_string()))?;
    if let Some(list) = v.get_mut("agents").and_then(Value::as_array_mut) {
        super::waiting::mark_agents(list, &waiting);
    }
    v.insert("waiting".into(), Value::Array(waiting));
    let mut questions = json!({"open": open});
    if !answered.is_empty() {
        questions["answered"] = Value::Array(answered);
    }
    v.insert("questions".into(), questions);
    if let Some(list) = v.get("agents").and_then(Value::as_array) {
        let av = agents_ver(list);
        v.insert("agents_ver".into(), json!(av));
    }
    // the slow parts: a request leaves them out when the page already holds them
    let slow: Map<String, Value> = SLOW_KEYS.iter().filter_map(|k| v.get(*k).map(|x| (k.to_string(), x.clone()))).collect();
    let slow_ver = hash12(&slow);
    let mut keys: Vec<&String> = slow.keys().collect();
    keys.sort();
    v.insert("slow_keys".into(), json!(keys));
    v.insert("slow_ver".into(), json!(slow_ver));
    let etag = sha1_hex(&[b"status", &serde_json::to_vec(&v).expect("JSON serialises")])[..16].to_string();
    Ok(Built { v, etag, static_key, slow_ver, made: Instant::now(), sample, asks: None, epoch })
}

pub fn get(app: &Arc<App>, req: &Req) -> Out {
    // an add-on that only reads the status (push alerts) says so: it is not someone looking, so it must not keep the sampler fast
    if req.header("X-Not-A-Viewer").is_none() && app.viewer_seen(when::now()) {
        app.wake();
        app.upstream.wake_gh();
    }
    match app.latest() {
        Some(Ok(_)) => {}
        Some(Err(e)) => return Out::text(500, &format!("the latest sample failed: {e}")),
        None => return Out::text(503, "no sample yet"),
    }
    let built = match held(app) {
        Some(b) => b,
        None => {
            let _one = app.status.building.lock().expect("status build lock");
            // another request may have built while this one waited
            match held(app) {
                Some(b) => b,
                None => match build_and_keep(app) {
                    Ok(b) => b,
                    Err(o) => return o,
                },
            }
        }
    };
    let tag = format!("\"{}\"", built.etag);
    if etag_matches(req.header("If-None-Match"), &built.etag) {
        return Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: vec![("ETag".into(), tag)], bare: None };
    }
    answer(&built, req).header("ETag", &tag)
}

/// The build cut down to what this client does not hold.
fn answer(built: &Built, req: &Req) -> Out {
    let mut v = built.v.clone();
    // Python: `float(...)`, and a ValueError means 0 (no filter); `nan` is no filter either; `inf` filters out every sample
    // fallback: a bad `since` means no filter, as Python (item 4 of plan/specs/stage3_fix.md)
    let since = req.param("since").and_then(|s| py_float(&s)).unwrap_or(0.0);
    if since > 0.0 {
        // the page keeps its own history; send only what is new
        // fallback: a history point with no time falls outside the window
        v["history"].as_array_mut().expect("history is a list").retain(|h| h["t"].as_f64().unwrap_or(0.0) > since);
        v.insert("history_since".into(), json!(since)); // an infinite `since` is null here; the body below says `Infinity`, as Python's `json.dumps`
    }
    let holds = |name: &str, ver: Option<&str>| ver.is_some() && req.param(name).as_deref() == ver;
    if holds("have", Some(&built.static_key)) {
        v["jobs"].as_array_mut().expect("jobs is a list").retain(live);
        if let Some(m) = v.get_mut("machine").and_then(Value::as_object_mut) {
            if m.contains_key("disks") {
                m.insert("disks".into(), Value::Null);
            }
        }
        v.insert("static_same".into(), json!(true));
    }
    let drop_held: Vec<&str> = [("ghave", "github_ver", "github"), ("pdv", "plan_docs_ver", "plan_docs"), ("phave", "spec_projects_ver", "spec_projects"), ("ahave", "agents_ver", "agents")]
        .iter()
        .filter(|(param, ver, _)| holds(param, built.v.get(*ver).and_then(Value::as_str)))
        .map(|(_, _, block)| *block)
        .collect();
    for k in drop_held {
        v.remove(k);
    }
    if holds("shave", Some(&built.slow_ver)) {
        for k in SLOW_KEYS {
            v.remove(k);
        }
    }
    let mut out = Out::json(200, &Value::Object(v)).gz();
    if since == f64::INFINITY {
        out.body = replace_once(&out.body, b"\"history_since\":null", b"\"history_since\":Infinity");
    }
    out
}

/// `body` with the one `from` replaced by `to`; a body without exactly one `from` is a bug.
fn replace_once(body: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at: Vec<usize> = (0..=body.len().saturating_sub(from.len())).filter(|&i| body[i..].starts_with(from)).collect();
    assert_eq!(at.len(), 1, "expected one {:?} in the status body", String::from_utf8_lossy(from));
    [&body[..at[0]], to, &body[at[0] + from.len()..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_from_before_an_act_gives_way_to_the_first_reading_after_it() {
        // read at 10, the act ends at 11: nothing newer yet, then a reading of 11.5
        assert!(!predates(10.0, 11.0, 10.0));
        assert!(predates(10.0, 11.0, 11.5));
        // a build from a reading after the act stands
        assert!(!predates(11.5, 11.0, 12.0));
    }

    #[test]
    fn one_replacement_exactly() {
        assert_eq!(replace_once(b"{\"a\":null,\"b\":1}", b"\"a\":null", b"\"a\":Infinity"), b"{\"a\":Infinity,\"b\":1}");
        assert!(std::panic::catch_unwind(|| replace_once(b"{}", b"\"a\":null", b"x")).is_err());
    }
}
