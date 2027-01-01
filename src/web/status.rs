//! `GET /api/status`: the whole dashboard state, built at most once per [`BUILD_S`] and shared by every client. A request only
//! cuts that build down to what its client does not hold, and a client whose `If-None-Match` names the build gets a 304.
//! A client that sends `adelta=1` with the list version it holds (`ahave`) gets `agents_delta` in place of a changed `agents`:
//! the changed records whole, or with `afields=1` their changed fields, and of a list field the runs it keeps and its new items.
//! One that sends `jdelta=1` gets every job whatever `have` says, and with `jhave` gets `jobs_delta` in place of `jobs`.
//! One that holds no list and sends `slim=1` gets the records without [`AGENT_SLIM`] and [`JOB_SLIM`], under list versions marked
//! [`SLIM_MARK`]; the changes from such a version hold those fields.
//! The build reads many files (the project folders, some on the Windows drive): [`refresh_loop`] makes it beside the requests
//! while someone watches, so a poll does not wait for it, and once for a page being opened ([`Owed`]).

use super::http::{etag_matches, Out, Req};
use super::pyurl::py_float;
use super::sample::Sample;
use super::{assets::sha1_hex, pace, App};
use crate::agents::status::{list_vers, open_questions, versioned_field, AgentVer};
use crate::core::record::LIVE;
use crate::core::when;
use crate::run::diskwarn;
use serde_json::{json, Map, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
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
const SLOW_KEYS: [&str; 11] = ["replaced", "auto_held", "agent_collisions", "away", "nudge", "wait_pill", "waiting", "upstream", "cli_auth", "questions", "analytics_history"];

/// A slow part too, but only to a client that asks (`vpnslow=1`): the page that asks works out what counts seconds in it
/// itself. An older page, still cached, does not ask: it gets the VPN block in every answer, byte for byte as it did.
const ASKED_KEY: &str = "vpn";

/// How many states of a list (agents, jobs) are kept to send changes from: a client that holds an older one gets the whole list.
const STATES: usize = 64;

/// Fields of a session's record that the Map's first draw does not read (web/map.js never does; the page reads them only in a
/// session's open card, which fills in when they come): a slim answer leaves them out.
const AGENT_SLIM: [&str; 3] = ["recent", "ctx_hist", "last_text"];
/// The same of a job's record: the page reads `cmd` and `on_script` only under an open card's Details; nothing on the page reads
/// the other three.
const JOB_SLIM: [&str; 5] = ["on_script", "review", "cmd", "sealed_hidden", "cgroup"];
/// Ends the version of a list sent slim: a client that names it holds the list `VER` without the slim fields. No hash has it.
const SLIM_MARK: &str = "~s";

/// What changes are told from, of one field of a record: a hash of its value, or of each item of a list.
#[derive(Debug, PartialEq, Eq)]
enum FieldVer {
    Whole(u64),
    List(Vec<u64>),
}

/// The fields of a record, each by its name.
type Fields = Vec<(String, FieldVer)>;

/// What is kept of one record of a list that is sent as changes.
trait Listed {
    /// The list, as the log names it.
    const WHAT: &'static str;
    fn id(&self) -> &str;
    fn fields(&self) -> &[(String, FieldVer)];
}

/// One session of a state of the agent list: its id, the version of its record and a hash of each field. The states that hold the
/// same version of a record share its fields.
#[derive(Debug)]
struct AgentRec {
    id: String,
    ver: String,
    fields: Arc<Fields>,
}

impl Listed for AgentRec {
    const WHAT: &'static str = "agent list";
    fn id(&self) -> &str {
        &self.id
    }
    fn fields(&self) -> &[(String, FieldVer)] {
        &self.fields
    }
}

/// One job of a state of the job list: its id and a hash of each of its fields.
#[derive(Debug)]
struct JobVer {
    id: String,
    fields: Fields,
}

impl Listed for JobVer {
    const WHAT: &'static str = "job list";
    fn id(&self) -> &str {
        &self.id
    }
    fn fields(&self) -> &[(String, FieldVer)] {
        &self.fields
    }
}

fn value_hash(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    v.to_string().hash(&mut h);
    h.finish()
}

/// The fields of a session's record: all but `status_since` (never sent as a change), lists item by item, `projects` as its
/// version reads it.
fn agent_fields(m: &Map<String, Value>) -> Fields {
    m.iter()
        .filter(|(k, _)| *k != "status_since")
        .map(|(k, v)| {
            let f = match v {
                _ if k == "projects" => FieldVer::Whole(value_hash(&versioned_field(k, v))),
                Value::Array(items) => FieldVer::List(items.iter().map(value_hash).collect()),
                v => FieldVer::Whole(value_hash(v)),
            };
            (k.clone(), f)
        })
        .collect()
}

/// What is kept of `agents` (whose versions are `each`, in its order). A record whose version `last` holds keeps its fields.
fn agent_recs(each: Vec<AgentVer>, agents: &[Value], last: Option<&[AgentRec]>) -> Vec<AgentRec> {
    let held: HashMap<&str, &AgentRec> = last.into_iter().flatten().map(|a| (a.id.as_str(), a)).collect(); // fallback: with no state kept yet, no record's fields are held
    each.into_iter()
        .zip(agents)
        .map(|(v, a)| {
            let fields = match held.get(v.id.as_str()) {
                Some(h) if h.ver == v.ver => Arc::clone(&h.fields),
                _ => Arc::new(agent_fields(a.as_object().expect("a record with an id is an object"))),
            };
            AgentRec { id: v.id, ver: v.ver, fields }
        })
        .collect()
}

/// The versions of the records of `jobs`, in its order. `None` when a record is no object, has no id or two share one: changes
/// cannot name such a list's records.
fn job_vers(jobs: &[Value]) -> Option<Vec<JobVer>> {
    let mut seen: HashSet<&str> = HashSet::new();
    jobs.iter()
        .map(|j| {
            let fields = j.as_object()?;
            let id = fields.get("id").and_then(Value::as_str).filter(|id| seen.insert(*id))?;
            Some(JobVer { id: id.to_string(), fields: fields.iter().map(|(k, v)| (k.clone(), FieldVer::Whole(value_hash(v)))).collect() })
        })
        .collect()
}

/// One state of a list: its version (the status's `agents_ver` or `jobs_ver`) and its records' hashes, not the records.
struct State<T> {
    ver: String,
    /// `None`: its records cannot be named.
    each: Option<Arc<Vec<T>>>,
}

/// The latest states of a list, oldest first.
struct States<T> {
    kept: VecDeque<State<T>>,
    /// Since the server started: times a client asked for changes from a state not kept, plus times the job list stopped being
    /// one changes can name.
    missed: u64,
}

impl<T> Default for States<T> {
    fn default() -> Self {
        States { kept: VecDeque::new(), missed: 0 }
    }
}

impl<T: Listed> States<T> {
    /// Keep the state of this version; `true` if it was not kept yet.
    fn remember(&mut self, ver: &str, each: Option<Arc<Vec<T>>>) -> bool {
        // a state seen again moves to the newest end
        let at = self.kept.iter().position(|s| s.ver == ver);
        if let Some(i) = at {
            self.kept.remove(i);
        }
        self.kept.push_back(State { ver: ver.to_string(), each });
        while self.kept.len() > STATES {
            self.kept.pop_front();
        }
        at.is_none()
    }

    /// The records of the newest state kept, when changes can be told from it.
    fn newest(&self) -> Option<&[T]> {
        self.kept.back()?.each.as_ref().map(|e| e.as_slice())
    }

    /// Whether changes could be told from the newest state kept (true when none is kept yet).
    fn last_named(&self) -> bool {
        match self.kept.back() {
            Some(s) => s.each.is_some(),
            None => true,
        }
    }

    /// The records of the state `ver`, if changes can be told from it; else counted and said.
    fn base(&mut self, ver: &str) -> Option<Arc<Vec<T>>> {
        let found = self.kept.iter().find(|s| s.ver == ver).and_then(|s| s.each.clone());
        if found.is_none() {
            self.missed += 1;
            // `ver` comes from the request's query: show only its hex characters, at most 12, so it cannot forge or flood the log
            let shown: String = ver.chars().filter(|c| c.is_ascii_hexdigit()).take(12).collect();
            eprintln!("job serve: status: {} {shown:?} is not one to tell changes from: the whole list sent ({} times so far)", T::WHAT, self.missed);
        }
        found
    }
}

/// What `agents` (whose versions are `now`, in its order) became since the list `base_ver` with the records `base`: the
/// changed and new records whole, and `order` (every id) when the ids or their order differ; an id it leaves out has left.
fn agents_delta(base_ver: &str, base: &[AgentRec], now: &[AgentRec], agents: &[Value]) -> Value {
    let held: HashMap<&str, &str> = base.iter().map(|a| (a.id.as_str(), a.ver.as_str())).collect();
    let changed: Vec<&Value> = agents.iter().zip(now).filter(|(_, n)| held.get(n.id.as_str()) != Some(&n.ver.as_str())).map(|(a, _)| a).collect();
    let mut delta = json!({"base": base_ver, "changed": changed});
    if !base.iter().map(|a| &a.id).eq(now.iter().map(|a| &a.id)) {
        delta["order"] = json!(now.iter().map(|a| a.id.as_str()).collect::<Vec<_>>());
    }
    delta
}

/// The list `items` (whose hashes are `new`) as runs `[start, count]` of the held list (hashes `old`) and `{"add": [items]}`.
fn list_ops(old: &[u64], new: &[u64], items: &[Value]) -> Value {
    enum Op {
        Copy(usize, usize),
        Add(Vec<Value>),
    }
    let mut at: HashMap<u64, usize> = HashMap::new();
    for (i, h) in old.iter().enumerate() {
        at.entry(*h).or_insert(i);
    }
    let mut ops: Vec<Op> = Vec::new();
    for (h, item) in new.iter().zip(items) {
        if let Some(Op::Copy(start, count)) = ops.last_mut() {
            if old.get(*start + *count) == Some(h) {
                *count += 1;
                continue;
            }
        }
        if let Some(&i) = at.get(h) {
            ops.push(Op::Copy(i, 1));
        } else if let Some(Op::Add(add)) = ops.last_mut() {
            add.push(item.clone());
        } else {
            ops.push(Op::Add(vec![item.clone()]));
        }
    }
    ops.into_iter()
        .map(|op| match op {
            Op::Copy(start, count) => json!([start, count]),
            Op::Add(add) => json!({"add": add}),
        })
        .collect()
}

/// What `records` (whose hashes are `now`, in its order) became since the list `base_ver` with the records `base`: `changed`,
/// for each record with other values its id and those fields; `whole`, the new records and those that lost a field (a patch
/// cannot say that, null being a value); `splice`, by id, each field that was and is a list as [`list_ops`]; and `order` as in
/// [`agents_delta`]. The fields `lacks` are no part of the held records (a slim list): each one a record has is sent.
fn field_changes<T: Listed>(base_ver: &str, base: &[T], now: &[T], records: &[Value], lacks: &[&str]) -> Value {
    let held: HashMap<&str, &T> = base.iter().map(|r| (r.id(), r)).collect();
    let (mut changed, mut whole, mut splice) = (Vec::new(), Vec::new(), Map::new());
    for (record, n) in records.iter().zip(now) {
        let Some(old) = held.get(n.id()) else {
            whole.push(record.clone());
            continue;
        };
        let was: HashMap<&str, &FieldVer> = old.fields().iter().filter(|(k, _)| !lacks.contains(&k.as_str())).map(|(k, f)| (k.as_str(), f)).collect();
        if n.fields().iter().filter(|(k, _)| was.contains_key(k.as_str())).count() < was.len() {
            whole.push(record.clone());
            continue;
        }
        let (mut patch, mut cuts) = (Map::new(), Map::new());
        for (k, f) in n.fields() {
            match (was.get(k.as_str()), f) {
                (Some(&w), f) if w == f => {}
                (Some(FieldVer::List(held)), FieldVer::List(new)) => {
                    cuts.insert(k.clone(), list_ops(held, new, record[k.as_str()].as_array().expect("a list field is a list")));
                }
                _ => {
                    patch.insert(k.clone(), record[k.as_str()].clone());
                }
            }
        }
        if !patch.is_empty() {
            patch.insert("id".into(), json!(n.id()));
            changed.push(Value::Object(patch));
        }
        if !cuts.is_empty() {
            splice.insert(n.id().to_string(), Value::Object(cuts));
        }
    }
    let mut delta = json!({"base": base_ver, "changed": changed, "whole": whole});
    if !splice.is_empty() {
        delta["splice"] = Value::Object(splice);
    }
    if !base.iter().map(|r| r.id()).eq(now.iter().map(|r| r.id())) {
        delta["order"] = json!(now.iter().map(|r| r.id()).collect::<Vec<_>>());
    }
    delta
}

/// The kept state a client's list version names, and the fields its copy lacks: `slim` when it was sent slim, else none.
fn held_list<'a>(held: &'a str, slim: &'static [&'static str]) -> (&'a str, &'static [&'static str]) {
    match held.strip_suffix(SLIM_MARK) {
        Some(kept) => (kept, slim),
        None => (held, &[]),
    }
}

/// Whether the request is for a slim answer: `slim=1` from a client that names no list it holds (one that does gets changes).
fn wants_slim(req: &Req) -> bool {
    req.param("slim").as_deref() == Some("1") && req.param("ahave").is_none() && req.param("jhave").is_none()
}

/// In `v`, the answer to a client that asked for a slim one, take the slim fields out of every record and mark the lists'
/// versions.
fn cut_heavy(v: &mut Map<String, Value>) {
    for (list, ver, heavy) in [("agents", "agents_ver", &AGENT_SLIM[..]), ("jobs", "jobs_ver", &JOB_SLIM[..])] {
        let Some(Value::Array(records)) = v.get_mut(list) else { continue }; // fallback: an answer with no such list has nothing to leave out
        for r in records.iter_mut().filter_map(Value::as_object_mut) {
            for k in heavy {
                // shift_remove keeps the other keys where they are
                r.shift_remove(*k);
            }
        }
        let Some(marked) = v.get(ver).and_then(Value::as_str).map(|s| format!("{s}{SLIM_MARK}")) else { continue }; // fallback: a list with no version is sent whole next time
        v.insert(ver.to_string(), json!(marked));
    }
}

/// In `v`, the answer to a client that asked for changes (`adelta=1`), put `agents_delta` in place of the `agents` it
/// does not hold, when the list it names (`ahave`) is kept: with `afields=1` as [`field_changes`], else as [`agents_delta`].
/// Otherwise the whole list stays.
fn cut_agents(v: &mut Map<String, Value>, now: Option<&[AgentRec]>, req: &Req, states: &Mutex<States<AgentRec>>) {
    if req.param("adelta").as_deref() != Some("1") || !v.contains_key("agents") {
        return;
    }
    // a client that holds no list names none; a list whose records cannot be named was said when first built
    let (Some(held), Some(now)) = (req.param("ahave"), now) else { return };
    let (kept, lacks) = held_list(&held, &AGENT_SLIM);
    let fields = req.param("afields").as_deref() == Some("1");
    // whole records cannot bring the fields a slim list lacks to a record that did not change: the whole list
    if !fields && !lacks.is_empty() {
        return;
    }
    let Some(base) = states.lock().expect("agent states lock").base(kept) else { return };
    let Some(Value::Array(agents)) = v.get("agents") else { return }; // fallback: an `agents` that is no list is sent as it is
    let delta = if fields { field_changes(&held, &base, now, agents, lacks) } else { agents_delta(&held, &base, now, agents) };
    v.remove("agents");
    v.insert("agents_delta".into(), delta);
}

/// In `v`, which holds every job, put `jobs_delta` in place of `jobs` for a client that asked for changes (`jdelta=1`) from a
/// kept list (`jhave`). Otherwise the whole list stays.
fn cut_jobs(v: &mut Map<String, Value>, now: Option<&[JobVer]>, req: &Req, states: &Mutex<States<JobVer>>) {
    if req.param("jdelta").as_deref() != Some("1") {
        return;
    }
    // a client that holds no list names none; a list whose records cannot be named was said when first built
    let (Some(held), Some(now)) = (req.param("jhave"), now) else { return };
    let (kept, lacks) = held_list(&held, &JOB_SLIM);
    let Some(base) = states.lock().expect("job states lock").base(kept) else { return };
    let Some(Value::Array(jobs)) = v.get("jobs") else { return }; // fallback: a `jobs` that is no list is sent as it is
    let delta = field_changes(&held, &base, now, jobs, lacks);
    v.remove("jobs");
    v.insert("jobs_delta".into(), delta);
}

/// A VPN block as a client that asks reads it: a stalled reading (it has a `read_t`) has no age in its words, which that client
/// counts from `read_t`.
fn word_without_age(vpn: &mut Value) {
    if vpn.get("read_t").is_some() {
        vpn["reason"] = json!("no reading");
    }
}

/// `slow_ver` for a client that asks: its own, so that a copy held from an answer to no such client (the page's first request
/// has no query) is not taken to include the VPN block. `vpn.up_s` is no part of it: the client counts it from `vpn.since`.
fn asked_version(slow_ver: &str, vpn: Option<&Value>) -> String {
    let Some(mut vpn) = vpn.cloned() else { return format!("{slow_ver}v") }; // fallback: no `[vpn]` in the config, so no block to tell
    word_without_age(&mut vpn);
    vpn.as_object_mut().expect("the VPN block is an object").remove("up_s");
    format!("{}v", hash12(&(slow_ver, vpn)))
}

/// In `v`, leave out the slow parts when the client names their version (`shave`). To a client that does not send `vpnslow=1`,
/// [`ASKED_KEY`] is no slow part and its block has no `read_t`.
fn cut_slow(v: &mut Map<String, Value>, slow_ver: &str, asked_ver: &str, req: &Req) {
    let asked = req.param("vpnslow").as_deref() == Some("1");
    let ver = if asked { asked_ver } else { slow_ver };
    if let Some(vpn) = v.get_mut(ASKED_KEY) {
        if asked {
            word_without_age(vpn);
            let keys = v.get_mut("slow_keys").and_then(Value::as_array_mut).expect("a build has its slow keys");
            let at = keys.partition_point(|k| k.as_str().expect("a key is text") < ASKED_KEY);
            keys.insert(at, json!(ASKED_KEY));
        } else {
            // shift_remove keeps the other keys where they are
            vpn.as_object_mut().expect("the VPN block is an object").shift_remove("read_t");
        }
    }
    if req.param("shave").as_deref() == Some(ver) {
        for k in SLOW_KEYS {
            v.remove(k);
        }
        if asked {
            v.remove(ASKED_KEY);
        }
    }
    v.insert("slow_ver".into(), json!(ver));
}

/// One build: the whole answer, and the versions of the parts a client may already hold.
struct Built {
    v: Map<String, Value>,
    /// Without quotes, as `etag_matches` takes it.
    etag: String,
    static_key: String,
    slow_ver: String,
    /// `slow_ver` as a client that sends `vpnslow=1` is told it ([`asked_version`]).
    asked_ver: String,
    /// What is kept of the records of `agents`, in its order; `None` without a list, or when they cannot be named.
    agent_vers: Option<Arc<Vec<AgentRec>>>,
    /// The same of `jobs`; `None` when they cannot be named.
    job_vers: Option<Arc<Vec<JobVer>>>,
    made: Instant,
    /// The reading it was built from.
    sample: Arc<Sample>,
    /// [`super::voice_question::Held::stamp`] of the build: a held question that came or went makes this build old. `None` when
    /// one did so while it was built: it is not reused.
    asks: Option<u64>,
    /// The page's POSTs counted before the build started: one more since and this build is old.
    epoch: u64,
}

/// The one build the refresher owes a page being opened, watched or not: from the first reading that is not `had`.
struct Owed {
    /// The latest reading when the page asked; its early answer is built from this or an older one.
    had: Option<Result<Arc<Sample>, String>>,
    /// Dropped then if no newer reading came; seconds since 1970.
    until: f64,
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
    owed: Mutex<Option<Owed>>,
    agent_states: Mutex<States<AgentRec>>,
    job_states: Mutex<States<JobVer>>,
    side: Mutex<super::side::Versions>,
}

impl StatusCache {
    /// Something the user did on the page, now over, may have changed the status: the next request builds anew, and so does the
    /// first one after a reading taken since.
    pub fn changed(&self) {
        self.posted.store(when::now().to_bits(), Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// A page is being opened: owe it one build from a reading newer than `had`. A second page before that build shares it.
    pub(super) fn owe(&self, had: Option<Result<Arc<Sample>, String>>, now: f64) {
        *self.owed.lock().expect("owed lock") = Some(Owed { had, until: now + pace::ASKED_FOR_S });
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

/// The reading the owed build is due from: a newer one than the opening page was answered from. Settles the debt then, and
/// drops one past its time.
fn owed_due(app: &App, now: f64) -> Option<Arc<Sample>> {
    let mut owed = app.status.owed.lock().expect("owed lock");
    let o = owed.as_ref()?;
    if !pace::holds(o.until, now) {
        *owed = None;
        return None;
    }
    let Some(Ok(s)) = app.latest() else { return None }; // fallback: a failed or missing sample is the request's to report; the debt stays until its time
    if matches!(&o.had, Some(Ok(had)) if Arc::ptr_eq(had, &s)) {
        return None;
    }
    *owed = None;
    Some(s)
}

/// One turn of the refresher: build if a build is due at `now`, and say whether one was made. While someone watches, the kept
/// build is renewed once it is [`BUILD_S`] old; an [`Owed`] build is made at once, however young the kept one is.
pub fn refresh_step(app: &Arc<App>, now: f64) -> Result<bool, Out> {
    // asked first: a watched turn must settle the debt too
    let owed = owed_due(app, now);
    // a failed or missing sample is the request's to report
    let renew = app.watched(now) && matches!(app.latest(), Some(Ok(_))) && !app.status.built.lock().expect("status lock").as_ref().is_some_and(|b| b.made.elapsed() < BUILD_S && !misses_an_act(app, b));
    if !renew && owed.is_none() {
        return Ok(false);
    }
    let _one = app.status.building.lock().expect("status build lock");
    // a request may have built from the owed reading, also while this turn waited for it
    if !renew && owed.is_some_and(|s| app.status.built.lock().expect("status lock").as_ref().is_some_and(|b| Arc::ptr_eq(&b.sample, &s))) {
        return Ok(false);
    }
    build_and_keep(app).map(|_| true)
}

/// Keep a fresh build at hand while someone watches, and make the owed one. Never returns; `serve` runs it on a thread of its
/// own.
pub fn refresh_loop(app: Arc<App>) {
    app.status.refreshing.store(true, Ordering::SeqCst);
    let mut said = String::new();
    loop {
        std::thread::sleep(REFRESH_TICK);
        match refresh_step(&app, when::now()) {
            Ok(true) => said.clear(),
            Ok(false) => {}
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

/// The version of the slow parts (`slow_ver`). What counts seconds on its own is not part of it (a client keeps the value it was
/// last sent): `auto_held.idle_for_s`; `auto_held.idle_since` (the page does not read it, and it comes and goes as this machine
/// turns busy and idle); `auto_held.reason` while `starts_at` is set (it words the minutes to the start, which the
/// page counts down from `starts_at` itself); `nudge.wait_s` and a parked session's `age_s` (the page reads the times
/// `nudge.wait_until` and `parked[].t`). The VPN block is versioned apart ([`asked_version`]).
fn slow_version(slow: &Map<String, Value>) -> String {
    let mut s = slow.clone();
    if let Some(a) = s.get_mut("auto_held").and_then(Value::as_object_mut) {
        a.remove("idle_for_s");
        a.remove("idle_since");
        if a.get("starts_at").is_some_and(|t| !t.is_null()) {
            a.remove("reason");
        }
    }
    if let Some(n) = s.get_mut("nudge").and_then(Value::as_object_mut) {
        n.remove("wait_s");
        for p in n.get_mut("parked").and_then(Value::as_array_mut).into_iter().flatten() { // fallback: a block with no parked list has no ages to leave out
            p.as_object_mut().expect("a parked entry is an object").remove("age_s");
        }
    }
    hash12(&s)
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
    let rows = app.docs.add_status(&mut v, None, None).map_err(|e| fail(e.to_string()))?;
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
    let waiting = app.docs.waiting_list(&app.ctx, &v, &rows, &disk_warned, &open).map_err(|e| fail(e.to_string()))?;
    if let Some(list) = v.get_mut("agents").and_then(Value::as_array_mut) {
        super::waiting::mark_agents(list, &waiting);
    }
    v.insert("waiting".into(), Value::Array(waiting));
    let mut questions = json!({"open": open});
    if !answered.is_empty() {
        questions["answered"] = Value::Array(answered);
    }
    v.insert("questions".into(), questions);
    super::side::insert(&app.status.side, app, &mut v, when::now());
    super::asked::status_keys(app, &mut v); // `asked_ver` and `asked_unread`
    Ok(finish(&app.status, v, static_key, sample, epoch))
}

/// The versions of a build's parts, and what is kept of its lists to send changes from.
fn finish(cache: &StatusCache, mut v: Map<String, Value>, static_key: String, sample: Arc<Sample>, epoch: u64) -> Built {
    let mut agent_vers = None;
    if let Some(list) = v.get("agents").and_then(Value::as_array) {
        let vers = list_vers(list);
        let mut states = cache.agent_states.lock().expect("agent states lock");
        agent_vers = vers.each.map(|each| Arc::new(agent_recs(each, list, states.newest())));
        let new = states.remember(&vers.list, agent_vers.clone());
        if new && agent_vers.is_none() {
            eprintln!("job serve: status: a session with no id or two with one: agent list {} is only sent whole", vers.list);
        }
        v.insert("agents_ver".into(), json!(vers.list));
    }
    let jobs = v["jobs"].as_array().expect("jobs is a list");
    let (jobs_ver, job_vers) = (hash12(jobs), job_vers(jobs).map(Arc::new));
    {
        // said and counted once, when the list stops being nameable: a running job gives a new list every second
        let mut states = cache.job_states.lock().expect("job states lock");
        let was_named = states.last_named();
        if states.remember(&jobs_ver, job_vers.clone()) && job_vers.is_none() && was_named {
            states.missed += 1;
            eprintln!("job serve: status: a job with no id or two with one: from job list {jobs_ver} on, the list is only sent whole ({} times so far)", states.missed);
        }
    }
    v.insert("jobs_ver".into(), json!(jobs_ver));
    // the slow parts: a request leaves them out when the page already holds them
    let slow: Map<String, Value> = SLOW_KEYS.iter().filter_map(|k| v.get(*k).map(|x| (k.to_string(), x.clone()))).collect();
    let slow_ver = slow_version(&slow);
    let mut keys: Vec<&String> = slow.keys().collect();
    keys.sort();
    v.insert("slow_keys".into(), json!(keys));
    v.insert("slow_ver".into(), json!(slow_ver));
    let asked_ver = asked_version(&slow_ver, v.get(ASKED_KEY));
    let etag = sha1_hex(&[b"status", &serde_json::to_vec(&v).expect("JSON serialises")])[..16].to_string();
    Built { v, etag, static_key, slow_ver, asked_ver, agent_vers, job_vers, made: Instant::now(), sample, asks: None, epoch }
}

pub fn get(app: &Arc<App>, req: &Req) -> Out {
    // an add-on that only reads the status (push alerts) says so: it is not someone looking, so it must not keep the sampler fast
    if req.header("X-Not-A-Viewer").is_none() {
        if app.viewer_seen(when::now()) {
            app.wake();
            app.upstream.wake_gh();
        }
    } else if req.header("X-Early-Status").is_some() {
        // the offline copy, as a page is being opened: it is answered at once from the reading at hand, however old (waiting
        // for a new one would lose what asking early gains); the wake and the owed build make the next answer new sooner
        app.early_status_asked(when::now());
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
    // A slim answer is not the build it was cut from: it gets no ETag, else the next poll would be told it holds that build.
    if wants_slim(req) {
        return answer(&built, req, &app.status);
    }
    let tag = format!("\"{}\"", built.etag);
    if etag_matches(req.header("If-None-Match"), &built.etag) {
        return Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: vec![("ETag".into(), tag)], bare: None };
    }
    answer(&built, req, &app.status).header("ETag", &tag)
}

/// The build cut down to what this client does not hold.
fn answer(built: &Built, req: &Req, cache: &StatusCache) -> Out {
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
        // a client that asks for job changes holds the whole list: it gets every job
        if req.param("jdelta").as_deref() != Some("1") {
            v["jobs"].as_array_mut().expect("jobs is a list").retain(live);
        }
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
    cut_agents(&mut v, built.agent_vers.as_ref().map(|a| a.as_slice()), req, &cache.agent_states);
    cut_jobs(&mut v, built.job_vers.as_ref().map(|j| j.as_slice()), req, &cache.job_states);
    if wants_slim(req) {
        cut_heavy(&mut v);
    }
    cut_slow(&mut v, &built.slow_ver, &built.asked_ver, req);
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
    fn an_owed_build_behind_a_request_building_from_its_reading_is_skipped() {
        let dir = crate::core::testutil::scratch("status_owed_race");
        let home = dir.display().to_string();
        let cfg = format!("state_dir = \"{home}/state\"\naway_file = \"{home}/away-mode.md\"\naway_log = \"{home}/away-log.md\"\nroster = \"{home}/roster.md\"\nproject_roots = [\"{home}/code\"]\n");
        let cfg = crate::core::config::Config::parse(Some(&cfg), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = Arc::new(App::new(crate::cli::ctx::Ctx::with_config(cfg, dir.to_path_buf())));
        app.docs.load().unwrap();
        let sample = |cpu: f64| {
            let v = json!({"t": 1000.0, "jobs": [], "history": [], "machine": {"cpu_busy": cpu}, "headline": {"needs_you": 0, "working": 0}});
            Arc::new(Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: crate::web::idle::Decision { block: json!({}), start: None, end_rush: false } })
        };
        app.set_latest(Ok(sample(10.0)));
        let now = when::now();
        app.early_status_asked(now);
        app.set_latest(Ok(sample(55.0)));
        // the request holds the build lock while the refresher's turn starts, and builds from the new reading
        let request = app.status.building.lock().expect("status build lock");
        let turn = {
            let app = app.clone();
            std::thread::spawn(move || matches!(refresh_step(&app, now), Ok(false)))
        };
        std::thread::sleep(Duration::from_millis(500));
        assert!(build_and_keep(&app).is_ok());
        drop(request);
        assert!(turn.join().expect("the turn ran"), "built a second time from the same reading");
        assert_eq!(app.status.builds(), 1);
    }

    #[test]
    fn a_build_from_before_an_act_gives_way_to_the_first_reading_after_it() {
        // read at 10, the act ends at 11: nothing newer yet, then a reading of 11.5
        assert!(!predates(10.0, 11.0, 10.0));
        assert!(predates(10.0, 11.0, 11.5));
        // a build from a reading after the act stands
        assert!(!predates(11.5, 11.0, 12.0));
    }

    /// One session's record as a test needs it.
    fn agent(id: &str, x: u32) -> Value {
        json!({"id": id, "x": x, "status_t": 1.0, "status_since": 5})
    }

    /// The answer's `v` to `query` from a server that built `before` and then `now`, and the version of `before`.
    fn polled(before: &[Value], now: &[Value], query: &str) -> (Map<String, Value>, String) {
        let states = Mutex::new(States::default());
        let (old, new) = (list_vers(before), list_vers(now));
        let held = old.each.map(|e| Arc::new(agent_recs(e, before, None)));
        let each = new.each.map(|e| Arc::new(agent_recs(e, now, held.as_deref().map(Vec::as_slice))));
        states.lock().unwrap().remember(&old.list, held);
        states.lock().unwrap().remember(&new.list, each.clone());
        let target = format!("/api/status?{}", query.replace("BASE", &old.list));
        let req = Req { method: "GET".into(), target, headers: vec![], body: vec![], content_length: None, peer: None };
        let mut v = Map::new();
        v.insert("agents".into(), Value::Array(now.to_vec()));
        cut_agents(&mut v, each.as_ref().map(|a| a.as_slice()), &req, &states);
        (v, old.list)
    }

    /// What the page makes of `held` and a delta (web/index.html `agentsAfter`).
    fn applied(held: &[Value], delta: &Value) -> Vec<Value> {
        let find = |list: &[Value], id: &Value| list.iter().find(|a| a["id"] == *id).cloned();
        let order: Vec<Value> = match delta.get("order") {
            Some(o) => o.as_array().unwrap().clone(),
            None => held.iter().map(|a| a["id"].clone()).collect(),
        };
        let changed = delta["changed"].as_array().unwrap();
        order.iter().map(|id| find(changed, id).or_else(|| find(held, id)).expect("held or sent")).collect()
    }

    #[test]
    fn the_changes_give_the_whole_list() {
        let before = vec![agent("a", 1), agent("b", 1), agent("c", 1)];
        // (the list now, records sent, is the order sent)
        let cases: [(Vec<Value>, usize, bool); 5] = [
            (before.clone(), 0, false),                                                        // no change
            (vec![agent("a", 1), agent("b", 2), agent("c", 1)], 1, false),                     // one changed
            (vec![agent("a", 1), agent("c", 1)], 0, true),                                     // one gone
            (vec![agent("a", 1), agent("b", 1), agent("c", 1), agent("d", 1)], 1, true),       // one new
            (vec![agent("c", 1), agent("a", 1), agent("b", 1)], 0, true),                      // reorder
        ];
        for (now, sent, ordered) in cases {
            let (v, base) = polled(&before, &now, "adelta=1&ahave=BASE");
            assert!(!v.contains_key("agents"), "{now:?}");
            let delta = &v["agents_delta"];
            assert_eq!(delta["base"], json!(base));
            assert_eq!(delta["changed"].as_array().unwrap().len(), sent, "{now:?}");
            assert_eq!(delta.get("order").is_some(), ordered, "{now:?}");
            assert_eq!(applied(&before, delta), now);
        }
    }

    #[test]
    fn a_client_without_a_kept_list_or_not_asking_gets_the_whole_list() {
        let before = vec![agent("a", 1)];
        let now = vec![agent("a", 2)];
        for query in ["adelta=1&ahave=unknown00000", "adelta=1", "", "ahave=BASE", "adelta=0&ahave=BASE", "adelta=1&afields=1", "afields=1&ahave=BASE", "afields=1", "adelta=0&afields=1&ahave=BASE"] {
            let (v, _) = polled(&before, &now, query);
            assert_eq!(v["agents"], Value::Array(now.clone()), "{query}");
            assert!(!v.contains_key("agents_delta"), "{query}");
        }
        // a list whose records cannot be named is never a base
        let (v, _) = polled(&[json!({"x": 1})], &now, "adelta=1&ahave=BASE");
        assert_eq!(v["agents"], Value::Array(now.clone()));
    }

    fn version(v: &Value) -> String {
        slow_version(v.as_object().expect("an object"))
    }

    #[test]
    fn what_counts_seconds_does_not_change_the_slow_version() {
        let slow = |idle: u32, wait: u32, age: u32| json!({"auto_held": {"on": true, "idle_for_s": idle, "starts_at": 9000, "reason": format!("in {idle} min")},
            "nudge": {"wait_s": wait, "wait_until": 700, "parked": [{"title": "a", "t": 100, "age_s": age}]}});
        assert_eq!(version(&slow(10, 500, 60)), version(&slow(13, 497, 63)));
    }

    #[test]
    fn the_machine_going_busy_and_idle_alone_does_not_change_the_slow_version() {
        let slow = |since: Value| json!({"auto_held": {"on": true, "idle_since": since, "starts_at": null, "reason": "Nothing eligible: all held jobs need your OK."}});
        assert_eq!(version(&slow(json!(1000.5))), version(&slow(Value::Null)));
        assert_eq!(version(&slow(json!(1000.5))), version(&slow(json!(2000.5))));
    }

    #[test]
    fn the_vpn_time_up_and_reading_age_do_not_change_the_asked_version() {
        let version = |vpn: Value| asked_version("abc", Some(&vpn));
        let up = |up_s: u32, since: u32| json!({"state": "up", "since": since, "up_s": up_s});
        assert_eq!(version(up(10, 100)), version(up(11, 100)));
        assert_ne!(version(up(10, 100)), version(up(10, 200)));
        // a stalled reading: its time is part of the version and stands still; the age is the client's to count
        let stalled = |age: u32, read_t: u32| json!({"state": "unknown", "up_s": null, "reason": format!("no reading for {age} s"), "read_t": read_t});
        assert_eq!(version(stalled(200, 100)), version(stalled(201, 100)));
        assert_ne!(version(stalled(200, 100)), version(stalled(200, 200)));
        assert_ne!(version(stalled(200, 100)), version(json!({"state": "unknown", "up_s": null, "reason": "not read yet"})));
        assert_ne!(asked_version("abd", Some(&up(10, 100))), version(up(10, 100)));
        assert_eq!(asked_version("abc", None), "abcv");
    }

    #[test]
    fn a_reason_with_no_countdown_is_part_of_the_slow_version() {
        let slow = |why: &str| json!({"auto_held": {"starts_at": null, "reason": why}});
        assert_ne!(version(&slow("No held jobs.")), version(&slow("Off")));
    }

    #[test]
    fn a_real_change_of_each_slow_key_changes_the_slow_version() {
        let base: Map<String, Value> = SLOW_KEYS.iter().map(|k| (k.to_string(), json!({"v": 1}))).collect();
        for k in SLOW_KEYS {
            let mut changed = base.clone();
            changed.insert(k.to_string(), json!({"v": 2}));
            assert_ne!(slow_version(&base), slow_version(&changed), "{k}");
        }
        let nudge = |until: u32, t: u32| json!({"nudge": {"wait_until": until, "parked": [{"t": t}]}});
        assert_ne!(version(&nudge(700, 100)), version(&nudge(800, 100)));
        assert_ne!(version(&nudge(700, 100)), version(&nudge(700, 200)));
    }

    /// What `cut_slow` leaves of an answer with a VPN block, to the query `query`.
    fn slow_cut(query: &str) -> Value {
        let mut v = json!({"away": 1, "vpn": {"state": "up"}, "slow_keys": ["away", "wait_pill"], "slow_ver": "abc"}).as_object().expect("an object").clone();
        let req = Req { method: "GET".into(), target: format!("/api/status?{query}"), headers: vec![], body: vec![], content_length: None, peer: None };
        cut_slow(&mut v, "abc", "defv", &req);
        Value::Object(v)
    }

    #[test]
    fn the_vpn_block_is_left_out_only_to_a_client_that_asks() {
        let vpn = json!({"state": "up"});
        // an older page: the VPN block in every answer, and not named among the slow parts it keeps
        for query in ["", "shave=abc", "shave=abc&vpnslow=0", "shave=defv"] {
            let got = slow_cut(query);
            assert_eq!(got["vpn"], vpn, "{query}");
            assert_eq!((got["slow_keys"].clone(), got["slow_ver"].clone()), (json!(["away", "wait_pill"]), json!("abc")), "{query}");
        }
        assert_eq!(slow_cut("shave=abc").get("away"), None);
        // a client that asks, holding the version of an answer that was to no such client: all again, the VPN named in its place
        let got = slow_cut("shave=abc&vpnslow=1");
        assert_eq!((got["away"].clone(), got["vpn"].clone()), (json!(1), vpn));
        assert_eq!((got["slow_keys"].clone(), got["slow_ver"].clone()), (json!(["away", "vpn", "wait_pill"]), json!("defv")));
        // and then holding that one: left out
        let got = slow_cut("shave=defv&vpnslow=1");
        assert_eq!((got.get("away"), got.get("vpn")), (None, None));
        assert_eq!(got["slow_keys"], json!(["away", "vpn", "wait_pill"]));
    }

    #[test]
    fn only_the_latest_states_are_kept() {
        let mut s: States<AgentRec> = States::default();
        for i in 0..=STATES {
            assert!(s.remember(&format!("v{i}"), Some(Arc::new(vec![]))));
        }
        assert!(!s.remember("v1", Some(Arc::new(vec![]))), "kept already");
        assert!(s.base("v0").is_none() && s.missed == 1);
        assert!(s.base("v1").is_some() && s.missed == 1);
    }

    /// A list field after its changes, as web/index.html `spliced` makes it; a slice past the end panics where the page throws.
    fn page_spliced(old: &Value, ops: &Value) -> Vec<Value> {
        let old = old.as_array().expect("a held list");
        ops.as_array()
            .expect("a list of ops")
            .iter()
            .flat_map(|op| match op.as_array() {
                Some(run) => {
                    let (start, count) = (run[0].as_u64().expect("a start") as usize, run[1].as_u64().expect("a count") as usize);
                    old[start..start + count].to_vec()
                }
                None => op["add"].as_array().expect("added items").clone(),
            })
            .collect()
    }

    /// What the page makes of `held` and a delta of fields at the answer's time `t`: web/index.html `agentsAfter`, its throws
    /// as panics.
    fn page_applied(held: &[Value], delta: &Value, t: f64) -> Vec<Value> {
        let id_of = |a: &Value| a["id"].as_str().expect("an id").to_string();
        let by_id = |list: Option<&Value>| -> HashMap<String, Value> {
            list.and_then(Value::as_array).into_iter().flatten().map(|a| (id_of(a), a.clone())).collect()
        };
        let fields = delta.get("whole").is_some();
        let kept: HashMap<String, &Value> = held.iter().map(|a| (id_of(a), a)).collect();
        let (changed, whole) = (by_id(delta.get("changed")), by_id(delta.get("whole")));
        let none = Map::new();
        let cuts = match delta.get("splice") {
            Some(s) => s.as_object().expect("splice is an object"),
            None => &none,
        };
        let order: Vec<String> = match delta.get("order") {
            Some(o) => o.as_array().expect("an order").iter().map(|i| i.as_str().expect("an id").to_string()).collect(),
            None => held.iter().map(id_of).collect(),
        };
        let named: HashSet<&str> = order.iter().map(String::as_str).collect();
        for id in changed.keys().chain(whole.keys()).chain(cuts.keys()) {
            assert!(named.contains(id.as_str()), "a change to a session not in the list: {id}");
        }
        let since = |mut a: Value| {
            let s = (t - a["status_t"].as_f64().expect("a status time")).round().max(0.0) as i64;
            a["status_since"] = json!(s);
            a
        };
        order
            .iter()
            .map(|id| {
                if let Some(a) = whole.get(id) {
                    return a.clone();
                }
                if !fields {
                    if let Some(a) = changed.get(id) {
                        return a.clone();
                    }
                }
                let a: &Value = kept.get(id).copied().unwrap_or_else(|| panic!("a session that is not held: {id}"));
                let mut next = a.clone();
                if let Some(patch) = changed.get(id) {
                    next.as_object_mut().expect("a record").extend(patch.as_object().expect("a patch").clone());
                }
                if let Some(cut) = cuts.get(id) {
                    for (k, ops) in cut.as_object().expect("cuts by field") {
                        next[k.as_str()] = Value::Array(page_spliced(&a[k.as_str()], ops));
                    }
                }
                since(next)
            })
            .collect()
    }

    /// One session's record with a list field.
    fn worker(id: &str, x: u32, log: Value) -> Value {
        json!({"id": id, "x": x, "log": log, "status_t": 1.0, "status_since": 5})
    }

    #[test]
    fn the_field_changes_give_the_whole_list() {
        let a = || worker("a", 1, json!([[1, 1]]));
        let b = |x: u32, log: Value| worker("b", x, log);
        let before = vec![a(), b(1, json!([10, 11, 12]))];
        let cases: Vec<Vec<Value>> = vec![
            before.clone(),
            vec![a(), b(2, json!([10, 11, 12]))],                                             // one field
            vec![a(), b(1, json!([10, 11, 12, 13]))],                                         // appended
            vec![a(), b(1, json!([11, 12, 13]))],                                             // a sliding window
            vec![a(), b(1, json!([10, 99, 12]))],                                             // changed in the middle
            vec![a(), b(1, json!([]))],                                                       // emptied
            vec![a(), b(1, Value::Null)],                                                     // no list any more
            vec![a(), json!({"id": "b", "x": 1, "status_t": 1.0, "status_since": 5})],        // a removed field
            vec![a()],                                                                        // a removed session
            vec![a(), b(1, json!([10, 11, 12])), worker("c", 1, json!([]))],                  // a new session
            vec![b(1, json!([10, 11, 12])), a()],                                             // reorder
        ];
        for now in cases {
            let (v, base) = polled(&before, &now, "adelta=1&afields=1&ahave=BASE");
            assert!(!v.contains_key("agents"), "{now:?}");
            assert_eq!(v["agents_delta"]["base"], json!(base));
            assert_eq!(page_applied(&before, &v["agents_delta"], 6.0), now);
        }
        // one field before and after: items equal at several places, lists in items, another kind of value, shrinking, sliding
        let pairs = [
            (json!([5, 5, 7, 5]), json!([7, 5, 5, 5, 5])),
            (json!([1, 2, 1, 2]), json!([2, 1, 2, 1, 1])),
            (json!([[1, [2, 3]], [1, [2, 3]], [4]]), json!([[4], [1, [2, 3]], [[5]], []])),
            (json!("text"), json!([1, 2])),
            (Value::Null, json!([1])),
            (json!([1, 2]), json!({"0": 1})),
            (json!([1, 2]), json!("text")),
            (json!([1, 2, 3, 4, 5]), json!([2, 4])),
            (json!([1, 2, 3, 4]), json!([3, 4, 5, 6])),
            (json!([1, 2, 3, 4, 5]), json!([1, 2, 9, 4, 5])),
            (json!([]), json!([1])),
            (json!([1]), json!([])),
            (json!([]), json!([[]])),
        ];
        for (was, is) in pairs {
            let (from, to) = (vec![a(), b(1, was.clone())], vec![a(), b(2, is.clone())]);
            let (v, _) = polled(&from, &to, "adelta=1&afields=1&ahave=BASE");
            assert_eq!(page_applied(&from, &v["agents_delta"], 6.0), to, "{was} -> {is}");
        }
        // the changed fields alone, and of a list the run it keeps and the new item
        let (v, _) = polled(&before, &[a(), b(2, json!([11, 12, 13]))], "adelta=1&afields=1&ahave=BASE");
        assert_eq!(v["agents_delta"]["changed"], json!([{"id": "b", "x": 2}]));
        assert_eq!(v["agents_delta"]["splice"], json!({"b": {"log": [[1, 2], {"add": [13]}]}}));
        // `projects` is sent when its names differ, not for their counts
        let in_project = |n: u32| vec![json!({"id": "a", "projects": [{"name": "alpha", "n": n}]})];
        let (v, _) = polled(&in_project(1), &in_project(2), "adelta=1&afields=1&ahave=BASE");
        assert_eq!(v["agents_delta"]["changed"], json!([]));
        assert!(v["agents_delta"].get("splice").is_none());
        // names only are compared: not the order either; a new name sends the field whole
        let of = |ps: Value| vec![json!({"id": "a", "projects": ps})];
        let was = of(json!([{"name": "alpha", "n": 2}, {"name": "beta", "n": 1}]));
        let (v, _) = polled(&was, &of(json!([{"name": "beta", "n": 3}, {"name": "alpha", "n": 1}])), "adelta=1&afields=1&ahave=BASE");
        assert_eq!(v["agents_delta"]["changed"], json!([]));
        let now = json!([{"name": "gamma", "n": 1}, {"name": "alpha", "n": 2}, {"name": "beta", "n": 1}]);
        let (v, _) = polled(&was, &of(now.clone()), "adelta=1&afields=1&ahave=BASE");
        assert_eq!(v["agents_delta"]["changed"], json!([{"id": "a", "projects": now}]));
        // a list that is not kept: the whole list
        let (v, _) = polled(&before, &before, "adelta=1&afields=1&ahave=unknown00000");
        assert_eq!(v["agents"], Value::Array(before.clone()));
    }

    /// The server's build of `list`, after those `states` holds, as [`build`] keeps it: its version and records.
    fn build_list(states: &Mutex<States<AgentRec>>, list: &[Value]) -> (String, Option<Arc<Vec<AgentRec>>>) {
        let vers = list_vers(list);
        let mut states = states.lock().unwrap();
        let each = vers.each.map(|each| Arc::new(agent_recs(each, list, states.newest())));
        states.remember(&vers.list, each.clone());
        (vers.list, each)
    }

    /// One poll, at time `t`, of a page that holds `page` (a list's version and its records), answered from the build of `now`;
    /// the delta it was sent, if one was.
    fn page_poll(states: &Mutex<States<AgentRec>>, page: &mut Option<(String, Vec<Value>)>, built: &(String, Option<Arc<Vec<AgentRec>>>), now: &[Value], t: f64) -> Option<Value> {
        if let Some((held, block)) = page.as_mut() {
            if *held == built.0 {
                *block = page_applied(block, &json!({"changed": [], "whole": []}), t); // nothing sent: the seconds alone
                return None;
            }
        }
        let query = match page.as_ref() {
            Some((held, _)) => format!("adelta=1&afields=1&ahave={held}"),
            None => "adelta=1&afields=1".to_string(),
        };
        let req = Req { method: "GET".into(), target: format!("/api/status?{query}"), headers: vec![], body: vec![], content_length: None, peer: None };
        let mut v = Map::new();
        v.insert("agents".into(), Value::Array(now.to_vec()));
        cut_agents(&mut v, built.1.as_ref().map(|a| a.as_slice()), &req, states);
        let delta = v.get("agents_delta").cloned();
        let block = match &delta {
            Some(d) => page_applied(&page.as_ref().expect("changes go to a page that holds a list").1, d, t),
            None => v["agents"].as_array().expect("the whole list").clone(),
        };
        *page = Some((built.0.clone(), block));
        delta
    }

    /// `list` with `projects` as a version reads it: the names, which is all a client is promised of it.
    fn by_names(list: &[Value]) -> Vec<Value> {
        list.iter().map(|a| Value::Object(a.as_object().expect("a record").iter().map(|(k, v)| (k.clone(), versioned_field(k, v))).collect())).collect()
    }

    #[test]
    fn a_page_several_versions_back_gets_the_changes_since_its_own() {
        let c = |x: u32| worker("c", x, json!([x, x]));
        let lists = [
            vec![worker("a", 1, json!([1])), worker("b", 1, json!([10, 11]))],
            vec![worker("a", 1, json!([1, 2])), worker("b", 1, json!([10, 11]))],
            vec![worker("b", 2, json!([11])), worker("a", 1, json!([1, 2])), c(1)],
            vec![c(2), worker("a", 3, json!([2, 3, 1])), worker("b", 2, Value::Null)],
            vec![worker("a", 3, json!([3, 1, 4])), c(2)],
        ];
        let states = Mutex::new(States::default());
        let built: Vec<_> = lists.iter().map(|l| build_list(&states, l)).collect();
        let last = lists.len() - 1;
        for held in 0..last {
            let mut page = Some((built[held].0.clone(), lists[held].clone()));
            let delta = page_poll(&states, &mut page, &built[last], &lists[last], 6.0).expect("its base is kept");
            assert_eq!(delta["base"], json!(built[held].0), "{held}");
            assert_eq!(page.expect("a list").1, lists[last], "{held}");
        }
    }

    #[test]
    fn a_base_no_longer_kept_gets_the_whole_list_counted_once() {
        let states = Mutex::new(States::default());
        let list = |x: usize| vec![worker("a", x as u32, json!([x]))];
        let built: Vec<_> = (0..=STATES).map(|x| build_list(&states, &list(x))).collect();
        let mut page = Some((built[0].0.clone(), list(0)));
        assert_eq!(page_poll(&states, &mut page, &built[STATES], &list(STATES), 6.0), None);
        assert_eq!(page.expect("a list").1, list(STATES));
        assert_eq!(states.lock().unwrap().missed, 1);
        // the oldest one still kept: its changes, and nothing more counted
        let mut page = Some((built[1].0.clone(), list(1)));
        assert!(page_poll(&states, &mut page, &built[STATES], &list(STATES), 6.0).is_some());
        assert_eq!(states.lock().unwrap().missed, 1);
    }

    /// A linear congruential generator: the same numbers on every run.
    struct Lcg(u64);

    impl Lcg {
        /// A number from 0 to `n - 1`.
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    /// Any value, from a few so that equal ones come often; lists and objects to two levels.
    fn random_item(r: &mut Lcg, depth: u32) -> Value {
        match r.below(if depth < 2 { 6 } else { 4 }) {
            0 => Value::from(r.below(3)),
            1 => Value::from(if r.below(2) == 0 { "a" } else { "b" }),
            2 => Value::Null,
            3 => Value::from(true),
            4 => {
                let n = r.below(4);
                Value::Array((0..n).map(|_| random_item(r, depth + 1)).collect())
            }
            _ => json!({"p": random_item(r, depth + 1)}),
        }
    }

    /// One change of a list field: a sliding window, an item changed, repeated, reordered, emptied, halved or inserted.
    fn random_list_change(r: &mut Lcg, list: &mut Vec<Value>) {
        let item = random_item(r, 1);
        let len = list.len() as u64;
        match r.below(7) {
            0 => {
                if len > 0 {
                    list.remove(0);
                }
                list.push(item);
            }
            1 if len > 0 => list[r.below(len) as usize] = item,
            2 => {
                let head: Vec<Value> = list.iter().take(3).cloned().collect();
                list.extend(head);
            }
            3 => list.reverse(),
            4 => list.clear(),
            5 => list.truncate(list.len() / 2),
            _ => list.insert(r.below(len + 1) as usize, item),
        }
        while list.len() > 12 {
            list.remove(0);
        }
    }

    /// A new session.
    fn random_record(r: &mut Lcg, next: &mut u32, t: i64) -> Value {
        *next += 1;
        let log: Vec<Value> = (0..r.below(6)).map(|_| random_item(r, 1)).collect();
        json!({"id": format!("s{next}"), "status_t": t - r.below(50) as i64, "status_since": 0, "log": log, "other": random_item(r, 0), "projects": [{"name": "P", "n": 1}]})
    }

    /// The list a step later: fields changed, set to another kind or lost; a session gone, new or moved.
    fn random_step(r: &mut Lcg, list: &mut Vec<Value>, next: &mut u32, t: i64) {
        for a in list.iter_mut() {
            if r.below(2) == 0 {
                continue;
            }
            let m = a.as_object_mut().expect("a record");
            for _ in 0..=r.below(3) {
                match r.below(6) {
                    0 => {
                        m.insert("status_t".into(), json!(t));
                    }
                    1 => {
                        let mut projects = Vec::new();
                        for name in ["P", "Q"] {
                            if r.below(2) == 0 {
                                projects.push(json!({"name": name, "n": r.below(9)}));
                            }
                        }
                        m.insert("projects".into(), Value::Array(projects));
                    }
                    k => {
                        let key = ["log", "log", "other", "extra"][k as usize - 2];
                        let roll = r.below(10);
                        if roll == 0 {
                            m.remove(key);
                        } else if roll < 8 && m.get(key).is_some_and(Value::is_array) {
                            random_list_change(r, m.get_mut(key).and_then(Value::as_array_mut).expect("a list"));
                        } else {
                            m.insert(key.to_string(), random_item(r, 0));
                        }
                    }
                }
            }
        }
        match r.below(10) {
            0 if list.len() > 1 => {
                list.remove(r.below(list.len() as u64) as usize);
            }
            1 if list.len() < 6 => {
                let a = random_record(r, next, t);
                list.insert(r.below(list.len() as u64 + 1) as usize, a);
            }
            2 => {
                let (i, j) = (r.below(list.len() as u64) as usize, r.below(list.len() as u64) as usize);
                list.swap(i, j);
            }
            _ => {}
        }
    }

    #[test]
    fn random_runs_of_field_changes_give_the_whole_list() {
        let (mut deltas, mut splices, mut sent_whole, mut missed, mut bases) = (0, 0, 0, 0, 0);
        for seed in 1..=4u64 {
            let mut r = Lcg(seed);
            let states = Mutex::new(States::default());
            let mut next = 0;
            let mut list: Vec<Value> = (0..3).map(|_| random_record(&mut r, &mut next, 1000)).collect();
            let mut history = vec![list.clone()];
            // pages that poll every step, about every fourth, and every hundredth (by then its base is no longer kept)
            let mut pages: [Option<(String, Vec<Value>)>; 3] = [None, None, None];
            // the last list built of each version: what a client that holds that version holds
            let mut lists: HashMap<String, Vec<Value>> = HashMap::new();
            for step in 0..300i64 {
                let t = 1000 + step;
                match r.below(16) {
                    0 | 1 => {}                                                          // nothing new
                    2 => list = history[r.below(history.len() as u64) as usize].clone(), // as it was once
                    _ => random_step(&mut r, &mut list, &mut next, t),
                }
                for a in &mut list {
                    let since = (t - a["status_t"].as_i64().expect("a status time")).max(0);
                    a["status_since"] = json!(since);
                }
                history.push(list.clone());
                let built = build_list(&states, &list);
                lists.insert(built.0.clone(), list.clone());
                // from every state still kept, the changes give the list of now
                if step % 10 == 9 {
                    let kept: Vec<String> = states.lock().unwrap().kept.iter().map(|s| s.ver.clone()).collect();
                    for ver in kept {
                        let mut page = Some((ver.clone(), lists[&ver].clone()));
                        page_poll(&states, &mut page, &built, &list, t as f64);
                        assert_eq!(by_names(&page.expect("a list").1), by_names(&list), "seed {seed}, step {step}, base {ver}");
                        bases += 1;
                    }
                }
                for (n, page) in pages.iter_mut().enumerate() {
                    let polls = match n {
                        0 => true,
                        1 => r.below(4) == 0,
                        _ => step % 100 == 0,
                    };
                    if !polls {
                        continue;
                    }
                    if let Some(delta) = page_poll(&states, page, &built, &list, t as f64) {
                        deltas += 1;
                        splices += u32::from(delta.get("splice").is_some());
                        sent_whole += u32::from(!delta["whole"].as_array().expect("whole records").is_empty());
                    }
                    assert_eq!(by_names(&page.as_ref().expect("a list").1), by_names(&list), "seed {seed}, step {step}, page {n}");
                }
            }
            missed += states.lock().unwrap().missed;
        }
        // the runs reached what they are for
        let counts = format!("{deltas} deltas, {splices} with splices, {sent_whole} with whole records, {missed} missed, {bases} kept bases");
        println!("{counts}");
        assert!(deltas > 100 && splices > 10 && sent_whole > 10 && missed > 0 && bases > 1000, "{counts}");
    }

    /// A build of a made-up state, as [`finish`] keeps it. The VPN reading has stalled.
    fn built_of(cache: &StatusCache, agents: Value, jobs: Value) -> Built {
        let vpn = json!({"state": "unknown", "since": null, "up_s": null, "limit_s": 36000, "reason": "no reading for 200 s", "read_t": 1000.0, "signin_url": "https://example.org/in", "notices": []});
        let v = json!({"history": [{"t": 1.0}, {"t": 2.0}], "machine": {"disks": null}, "jobs": jobs, "agents": agents, "waiting": [], "away": {"on": false}, "vpn": vpn, "questions": {"open": []}});
        let v = v.as_object().expect("an object").clone();
        let decision = crate::web::idle::Decision { block: Value::Null, start: None, end_rush: false };
        finish(cache, v, "abc".into(), Arc::new(Sample { v: Map::new(), t: 0.0, rates: Default::default(), decision }), 0)
    }

    fn asked(built: &Built, cache: &StatusCache, query: &str) -> String {
        let req = Req { method: "GET".into(), target: format!("/api/status?{query}"), headers: vec![], body: vec![], content_length: None, peer: None };
        String::from_utf8(answer(built, &req, cache).body).expect("JSON is text")
    }

    /// Two builds of the made-up state, and what a client that sends neither `afields` nor `vpnslow` is answered.
    fn old_client_answers() -> String {
        let cache = StatusCache::default();
        let first = built_of(&cache,
            json!([{"id": "a", "x": 1, "log": [1, 2], "status_t": 1.0, "status_since": 5}, {"id": "b", "x": 1, "status_t": 1.0, "status_since": 5}]),
            json!([{"id": "j1", "state": "running", "p": 1, "note": "n"}, {"id": "j2", "state": "running", "p": 1}, {"id": "j3", "state": "done"}]));
        let second = built_of(&cache,
            json!([{"id": "b", "x": 1, "status_t": 1.0, "status_since": 6}, {"id": "a", "x": 2, "log": [2, 3], "status_t": 1.0, "status_since": 6}, {"id": "c", "status_since": 0}]),
            json!([{"id": "j2", "state": "running"}, {"id": "j1", "state": "running", "p": 2, "note": "n"}, {"id": "j4", "state": "queued"}]));
        let (a, j, s) = (first.v["agents_ver"].as_str().expect("a version"), first.v["jobs_ver"].as_str().expect("a version"), second.v["slow_ver"].as_str().expect("a version"));
        let queries = [String::new(), "since=1".into(), "have=abc".into(), format!("adelta=1&ahave={a}"), format!("jdelta=1&jhave={j}&have=abc"), format!("shave={s}"), format!("adelta=1&ahave={}&vpnslow=0", "0".repeat(12))];
        let mut out = String::new();
        for q in queries {
            out += &format!("?{q}\n{}\n", asked(&second, &cache, &q));
        }
        out
    }

    /// Recorded from the code before `afields` and `vpnslow` existed, from the same two builds (its VPN block had no `read_t`). The bodies only: the ETag is a hash of the build,
    /// which during a stall holds `read_t`.
    const OLD_CLIENT_ANSWERS: &str = r#"?
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea"}
?since=1
{"history":[{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea","history_since":1.0}
?have=abc
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea","static_same":true}
?adelta=1&ahave=043585dd36b0
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"slow_ver":"125afefab2ea","waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"agents_delta":{"base":"043585dd36b0","changed":[{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"order":["b","a","c"]}}
?jdelta=1&jhave=5d61764e974f&have=abc
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"static_same":true,"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea","jobs_delta":{"base":"5d61764e974f","changed":[{"p":2,"id":"j1"}],"whole":[{"id":"j2","state":"running"},{"id":"j4","state":"queued"}],"order":["j2","j1","j4"]}}
?shave=125afefab2ea
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea","vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"jobs_ver":"51745f09b250","agents_ver":"5ad6c18fbcdc"}
?adelta=1&ahave=000000000000&vpnslow=0
{"history":[{"t":1.0},{"t":2.0}],"machine":{"disks":null},"jobs":[{"id":"j2","state":"running"},{"id":"j1","state":"running","p":2,"note":"n"},{"id":"j4","state":"queued"}],"agents":[{"id":"b","x":1,"status_t":1.0,"status_since":6},{"id":"a","x":2,"log":[2,3],"status_t":1.0,"status_since":6},{"id":"c","status_since":0}],"waiting":[],"away":{"on":false},"vpn":{"state":"unknown","since":null,"up_s":null,"limit_s":36000,"reason":"no reading for 200 s","signin_url":"https://example.org/in","notices":[]},"questions":{"open":[]},"agents_ver":"5ad6c18fbcdc","jobs_ver":"51745f09b250","slow_keys":["away","questions","waiting"],"slow_ver":"125afefab2ea"}
"#;

    #[test]
    fn a_client_that_sends_neither_new_parameter_is_answered_byte_for_byte_as_before() {
        assert_eq!(old_client_answers(), OLD_CLIENT_ANSWERS);
    }

    #[test]
    fn a_stalled_reading_is_worded_without_its_age_only_to_a_client_that_asks() {
        let cache = StatusCache::default();
        let built = built_of(&cache, json!([]), json!([]));
        let vpn = |q: &str| serde_json::from_str::<Value>(&asked(&built, &cache, q)).expect("JSON")["vpn"].clone();
        let old = vpn("");
        assert_eq!((old["reason"].clone(), old.get("read_t")), (json!("no reading for 200 s"), None));
        let new = vpn("vpnslow=1");
        assert_eq!((new["reason"].clone(), new["read_t"].clone()), (json!("no reading"), json!(1000.0)));
    }

    #[test]
    fn a_growing_age_resends_the_slow_parts_to_nobody() {
        let cache = StatusCache::default();
        let at = |age: u32| {
            let vpn = json!({"state": "unknown", "up_s": null, "reason": format!("no reading for {age} s"), "read_t": 1000.0});
            let v = json!({"jobs": [], "away": 1, "vpn": vpn}).as_object().expect("an object").clone();
            let decision = crate::web::idle::Decision { block: Value::Null, start: None, end_rush: false };
            finish(&cache, v, "abc".into(), Arc::new(Sample { v: Map::new(), t: 0.0, rates: Default::default(), decision }), 0)
        };
        let (a, b) = (at(200), at(201));
        for query in ["", "vpnslow=1"] {
            let ver = |built: &Built| serde_json::from_str::<Value>(&asked(built, &cache, query)).expect("JSON")["slow_ver"].clone();
            assert_eq!(ver(&a), ver(&b), "{query}");
        }
    }

    /// One job's record as a test needs it.
    fn job(id: &str, x: u32) -> Value {
        json!({"id": id, "state": "running", "x": x, "note": "n"})
    }

    /// The answer's `v` to `query` from a server that built the lists `built` in turn and answers with the last, and the
    /// version of each.
    fn jobs_polled(built: &[&[Value]], query: &str) -> (Map<String, Value>, Vec<String>) {
        let states = Mutex::new(States::default());
        let vers: Vec<String> = built.iter().map(hash12).collect();
        let each: Vec<Option<Arc<Vec<JobVer>>>> = built.iter().map(|jobs| job_vers(jobs).map(Arc::new)).collect();
        for (ver, e) in vers.iter().zip(&each) {
            states.lock().unwrap().remember(ver, e.clone());
        }
        let target = format!("/api/status?{}", query.replace("BASE", &vers[0]));
        let req = Req { method: "GET".into(), target, headers: vec![], body: vec![], content_length: None, peer: None };
        let mut v = Map::new();
        v.insert("jobs".into(), Value::Array(built[built.len() - 1].to_vec()));
        cut_jobs(&mut v, each[each.len() - 1].as_ref().map(|j| j.as_slice()), &req, &states);
        (v, vers)
    }

    /// What the page makes of `held` and a jobs delta (web/index.html `jobsAfter`).
    fn jobs_applied(held: &[Value], delta: &Value) -> Vec<Value> {
        let find = |list: &Value, id: &Value| list.as_array().unwrap().iter().find(|j| j["id"] == *id).cloned();
        let order: Vec<Value> = match delta.get("order") {
            Some(o) => o.as_array().unwrap().clone(),
            None => held.iter().map(|j| j["id"].clone()).collect(),
        };
        order
            .iter()
            .map(|id| {
                find(&delta["whole"], id).unwrap_or_else(|| {
                    let mut j = held.iter().find(|j| j["id"] == *id).expect("held or sent whole").clone();
                    if let Some(patch) = find(&delta["changed"], id) {
                        j.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
                    }
                    j
                })
            })
            .collect()
    }

    #[test]
    fn the_job_changes_give_the_whole_list() {
        let before = vec![job("a", 1), job("b", 1), job("c", 1)];
        let with = |b: Value| vec![job("a", 1), b, job("c", 1)];
        // (the list now, records changed, records sent whole, is the order sent)
        let cases: [(Vec<Value>, usize, usize, bool); 6] = [
            (before.clone(), 0, 0, false),                                                        // no change
            (with(job("b", 2)), 1, 0, false),                                                     // one field
            (with(json!({"id": "b", "state": "done", "x": null, "note": "n", "exit": 0})), 1, 0, false), // several, one new, one null
            (vec![job("a", 1), job("c", 1)], 0, 0, true),                                         // one gone
            (vec![job("a", 1), job("b", 1), job("c", 1), job("d", 1)], 0, 1, true),               // one new
            (vec![job("c", 1), job("a", 1), job("b", 1)], 0, 0, true),                            // reorder
        ];
        for (now, changed, whole, ordered) in cases {
            let (v, vers) = jobs_polled(&[&before, &now], "jdelta=1&jhave=BASE");
            assert!(!v.contains_key("jobs"), "{now:?}");
            let delta = &v["jobs_delta"];
            assert_eq!(delta["base"], json!(vers[0]));
            assert_eq!(delta["changed"].as_array().unwrap().len(), changed, "{now:?}");
            assert_eq!(delta["whole"].as_array().unwrap().len(), whole, "{now:?}");
            assert_eq!(delta.get("order").is_some(), ordered, "{now:?}");
            assert_eq!(jobs_applied(&before, delta), now);
        }
        // a changed job carries its id and the changed fields, no others
        let (v, _) = jobs_polled(&[&before, &with(job("b", 2))], "jdelta=1&jhave=BASE");
        assert_eq!(v["jobs_delta"]["changed"], json!([{"id": "b", "x": 2}]));
    }

    #[test]
    fn a_job_that_lost_a_field_is_sent_whole() {
        let before = vec![job("a", 1)];
        // the same number of fields: one gone, one new
        for now in [json!({"id": "a", "state": "running", "x": 1}), json!({"id": "a", "state": "running", "x": 1, "hint": "h"})] {
            let (v, _) = jobs_polled(&[&before, std::slice::from_ref(&now)], "jdelta=1&jhave=BASE");
            assert_eq!(v["jobs_delta"]["whole"], json!([now]));
            assert_eq!(v["jobs_delta"]["changed"], json!([]));
        }
    }

    #[test]
    fn clients_with_different_job_lists_each_get_their_changes() {
        let lists = [vec![job("a", 1)], vec![job("a", 2)], vec![job("a", 2), job("b", 1)]];
        let built: Vec<&[Value]> = lists.iter().map(Vec::as_slice).collect();
        let (_, vers) = jobs_polled(&built, "");
        for (held, ver) in vers.iter().enumerate().take(2) {
            let (v, _) = jobs_polled(&built, &format!("jdelta=1&jhave={ver}"));
            assert_eq!(v["jobs_delta"]["base"], json!(ver));
            assert_eq!(jobs_applied(&lists[held], &v["jobs_delta"]), lists[2]);
        }
    }

    #[test]
    fn a_job_client_without_a_kept_list_or_not_asking_gets_the_whole_list() {
        let before = vec![job("a", 1)];
        let now = vec![job("a", 2)];
        for query in ["jdelta=1&jhave=unknown00000", "jdelta=1", "", "jhave=BASE", "jdelta=0&jhave=BASE"] {
            let (v, _) = jobs_polled(&[&before, &now], query);
            assert_eq!(v["jobs"], Value::Array(now.clone()), "{query}");
            assert!(!v.contains_key("jobs_delta"), "{query}");
        }
        for unnamed in [vec![json!({"x": 1})], vec![job("a", 1), job("a", 2)], vec![json!(1)]] {
            assert!(job_vers(&unnamed).is_none(), "{unnamed:?}");
            let (v, _) = jobs_polled(&[&unnamed, &now], "jdelta=1&jhave=BASE");
            assert_eq!(v["jobs"], Value::Array(now.clone()));
        }
    }

    /// Sessions and jobs with every slim field, each beside fields that stay.
    fn heavy_lists(x: u32) -> (Value, Value) {
        let a = |id: &str| json!({"id": id, "x": x, "recent": [x], "ctx_hist": [[1, x]], "last_text": format!("said {x}"), "log": [x], "status_t": 1.0, "status_since": 5});
        let j = |id: &str| json!({"id": id, "state": "running", "x": x, "on_script": "s", "review": "r", "cmd": format!("run {x}"), "sealed_hidden": [], "cgroup": "g", "why": "w"});
        (json!([a("a"), a("b")]), json!([j("j1"), j("j2")]))
    }

    /// The answer of `built` to `query`, parsed.
    fn parsed(built: &Built, cache: &StatusCache, query: &str) -> Value {
        serde_json::from_str(&asked(built, cache, query)).expect("JSON")
    }

    #[test]
    fn a_slim_answer_lacks_the_listed_fields_and_nothing_else() {
        let cache = StatusCache::default();
        let (agents, jobs) = heavy_lists(1);
        let built = built_of(&cache, agents, jobs);
        let mut want = parsed(&built, &cache, "");
        for (list, heavy) in [("agents", &AGENT_SLIM[..]), ("jobs", &JOB_SLIM[..])] {
            for r in want[list].as_array_mut().expect("a list") {
                for k in heavy {
                    assert!(r.as_object_mut().expect("a record").shift_remove(*k).is_some(), "{list} {k} is in the made-up record");
                }
            }
        }
        for ver in ["agents_ver", "jobs_ver"] {
            want[ver] = json!(format!("{}~s", want[ver].as_str().expect("a version")));
        }
        assert_eq!(parsed(&built, &cache, "slim=1").to_string(), want.to_string());
        assert_eq!(asked(&built, &cache, "slim=0"), asked(&built, &cache, ""));
    }

    #[test]
    fn a_client_that_holds_a_list_gets_no_slim_answer() {
        let cache = StatusCache::default();
        let (agents, jobs) = heavy_lists(1);
        let built = built_of(&cache, agents, jobs);
        for held in ["adelta=1&afields=1&ahave=000000000000", "jdelta=1&jhave=000000000000"] {
            assert_eq!(asked(&built, &cache, &format!("slim=1&{held}")), asked(&built, &cache, held), "{held}");
        }
    }

    /// What a page that took a slim answer from the first build holds after its next poll, answered from `now`, and that answer.
    fn after_slim(cache: &StatusCache, first: &Built, now: &Built) -> (Value, Value, Value) {
        let slim = parsed(first, cache, "slim=1");
        let st = parsed(now, cache, &format!("jdelta=1&adelta=1&afields=1&ahave={}&jhave={}", slim["agents_ver"].as_str().expect("a version"), slim["jobs_ver"].as_str().expect("a version")));
        let agents = match st.get("agents_delta") {
            Some(d) => {
                assert_eq!(d["base"], slim["agents_ver"]);
                Value::Array(page_applied(slim["agents"].as_array().expect("a list"), d, 6.0))
            }
            None => st["agents"].clone(),
        };
        let jobs = match st.get("jobs_delta") {
            Some(d) => {
                assert_eq!(d["base"], slim["jobs_ver"]);
                Value::Array(jobs_applied(slim["jobs"].as_array().expect("a list"), d))
            }
            None => st["jobs"].clone(),
        };
        (agents, jobs, st)
    }

    #[test]
    fn the_changes_from_a_slim_list_give_the_whole_list() {
        let (agents, jobs) = heavy_lists(1);
        let (changed_agents, changed_jobs) = heavy_lists(2);
        let cases = [
            (agents.clone(), jobs.clone()),                                                       // nothing changed: the slim fields alone
            (changed_agents.clone(), changed_jobs.clone()),                                       // every record changed
            (json!([agents[1], agents[0]]), json!([jobs[1], jobs[0]])),                           // reordered
            (json!([agents[1], {"id": "c", "status_t": 1.0, "status_since": 5}]), json!([jobs[0], {"id": "j3", "state": "queued"}])), // gone and new
            (json!([{"id": "a", "status_t": 1.0, "status_since": 5}]), json!([{"id": "j1", "state": "done"}])), // fields lost, slim ones among them
        ];
        for (now_agents, now_jobs) in cases {
            let cache = StatusCache::default();
            let first = built_of(&cache, agents.clone(), jobs.clone());
            let now = built_of(&cache, now_agents.clone(), now_jobs.clone());
            let (a, j, st) = after_slim(&cache, &first, &now);
            assert!(st.get("agents_delta").is_some() && st.get("jobs_delta").is_some(), "{st}");
            assert_eq!(a, now_agents);
            assert_eq!(j, now_jobs);
        }
    }

    #[test]
    fn a_slim_list_no_longer_kept_gets_the_whole_list() {
        let cache = StatusCache::default();
        let (agents, jobs) = heavy_lists(0);
        let first = built_of(&cache, agents, jobs);
        let mut now = None;
        for x in 1..=STATES as u32 {
            let (agents, jobs) = heavy_lists(x);
            now = Some(built_of(&cache, agents, jobs));
        }
        let (agents, jobs) = heavy_lists(STATES as u32);
        let (a, j, st) = after_slim(&cache, &first, &now.expect("builds"));
        assert!(st.get("agents_delta").is_none() && st.get("jobs_delta").is_none(), "{st}");
        assert_eq!((a, j), (agents, jobs));
        assert_eq!((cache.agent_states.lock().unwrap().missed, cache.job_states.lock().unwrap().missed), (1, 1));
    }

    #[test]
    fn whole_records_are_not_told_from_a_slim_list() {
        let cache = StatusCache::default();
        let (agents, jobs) = heavy_lists(1);
        let built = built_of(&cache, agents.clone(), jobs);
        let slim = parsed(&built, &cache, "slim=1");
        let st = parsed(&built, &cache, &format!("adelta=1&ahave={}", slim["agents_ver"].as_str().expect("a version")));
        assert_eq!(st["agents"], agents);
        assert!(st.get("agents_delta").is_none());
    }

    /// Sets, empties, nulls, changes or takes away each of the fields `heavy` of `m`, about half of them.
    fn random_heavy(r: &mut Lcg, m: &mut Map<String, Value>, heavy: &[&str]) {
        for k in heavy {
            match r.below(12) {
                0 => {
                    m.shift_remove(*k);
                }
                1 => {
                    m.insert(k.to_string(), Value::Null);
                }
                2 => {
                    m.insert(k.to_string(), json!(""));
                }
                3 => {
                    m.insert(k.to_string(), json!([]));
                }
                4 => {
                    m.insert(k.to_string(), random_item(r, 0));
                }
                5 if m.get(*k).is_some_and(Value::is_array) => random_list_change(r, m.get_mut(*k).and_then(Value::as_array_mut).expect("a list")),
                _ => {}
            }
        }
    }

    /// A job's list a step later: fields and heavy fields changed or lost; a job gone, new or moved.
    fn random_jobs_step(r: &mut Lcg, jobs: &mut Vec<Value>, next: &mut u32) {
        for j in jobs.iter_mut() {
            if r.below(2) == 0 {
                continue;
            }
            let m = j.as_object_mut().expect("a record");
            random_heavy(r, m, &JOB_SLIM);
            let key = ["state", "why", "extra"][r.below(3) as usize];
            if r.below(8) == 0 && key != "state" {
                m.shift_remove(key);
            } else {
                m.insert(key.to_string(), if key == "state" { json!(["running", "done", "queued"][r.below(3) as usize]) } else { random_item(r, 0) });
            }
        }
        match r.below(6) {
            0 if !jobs.is_empty() => {
                jobs.remove(r.below(jobs.len() as u64) as usize);
            }
            1 if jobs.len() < 6 => {
                *next += 1;
                let mut j = Map::new();
                j.insert("id".into(), json!(format!("j{next}")));
                j.insert("state".into(), json!("running"));
                random_heavy(r, &mut j, &JOB_SLIM);
                random_heavy(r, &mut j, &JOB_SLIM);
                jobs.insert(r.below(jobs.len() as u64 + 1) as usize, Value::Object(j));
            }
            2 if jobs.len() > 1 => {
                let (i, k) = (r.below(jobs.len() as u64) as usize, r.below(jobs.len() as u64) as usize);
                jobs.swap(i, k);
            }
            _ => {}
        }
    }

    /// Over random runs: two clients (two tabs) take slim answers at random times; after 0 to 3 more builds, sometimes more than
    /// are kept, one poll with their slim versions gives every session and job whole, and the next needs nothing.
    #[test]
    fn random_slim_clients_hold_whole_records_after_one_poll() {
        let (mut polls, mut evicted, mut patched) = (0, 0, 0);
        for seed in 1..=6u64 {
            let mut r = Lcg(seed);
            let cache = StatusCache::default();
            let (mut next, mut jnext) = (0, 0);
            let mut agents: Vec<Value> = (0..3).map(|_| random_record(&mut r, &mut next, 1000)).collect();
            let mut jobs: Vec<Value> = Vec::new();
            let mut t = 1000i64;
            let mut tick = |r: &mut Lcg, agents: &mut Vec<Value>, jobs: &mut Vec<Value>, t: &mut i64| {
                *t += 1;
                random_step(r, agents, &mut next, *t);
                random_jobs_step(r, jobs, &mut jnext);
                for a in agents.iter_mut() {
                    let m = a.as_object_mut().expect("a record");
                    random_heavy(r, m, &AGENT_SLIM);
                    let since = (*t - m["status_t"].as_i64().expect("a status time")).max(0);
                    m.insert("status_since".into(), json!(since));
                }
            };
            for round in 0..150 {
                tick(&mut r, &mut agents, &mut jobs, &mut t);
                let first = built_of(&cache, json!(agents), json!(jobs));
                let slims = [parsed(&first, &cache, "slim=1"), parsed(&first, &cache, "slim=1&slim=1")];
                assert_eq!(slims[0], slims[1]);
                let slim = &slims[0];
                for (list, heavy) in [("agents", &AGENT_SLIM[..]), ("jobs", &JOB_SLIM[..])] {
                    assert!(slim[list].as_array().expect("a list").iter().all(|x| heavy.iter().all(|k| x.get(*k).is_none())), "{slim}");
                }
                let gap = if r.below(25) == 0 { STATES as u64 + 5 } else { r.below(4) };
                let mut now = first;
                for _ in 0..gap {
                    tick(&mut r, &mut agents, &mut jobs, &mut t);
                    now = built_of(&cache, json!(agents), json!(jobs));
                }
                let ask = format!("jdelta=1&adelta=1&afields=1&ahave={}&jhave={}", slim["agents_ver"].as_str().expect("a version"), slim["jobs_ver"].as_str().expect("a version"));
                let st = parsed(&now, &cache, &ask);
                let got_agents = match st.get("agents_delta") {
                    Some(d) => {
                        patched += d["changed"].as_array().expect("changes").len();
                        page_applied(slim["agents"].as_array().expect("a list"), d, t as f64)
                    }
                    None => st["agents"].as_array().expect("a list").clone(),
                };
                let got_jobs = match st.get("jobs_delta") {
                    Some(d) => jobs_applied(slim["jobs"].as_array().expect("a list"), d),
                    None => st["jobs"].as_array().expect("a list").clone(),
                };
                evicted += u32::from(st.get("agents_delta").is_none());
                assert_eq!(by_names(&got_agents), by_names(&agents), "seed {seed}, round {round}, gap {gap}");
                assert_eq!(got_jobs, jobs, "seed {seed}, round {round}, gap {gap}");
                // whole now: the versions it was given carry no slim mark, so no later poll depends on the slim lists
                for ver in ["agents_ver", "jobs_ver"] {
                    assert!(!st[ver].as_str().expect("a version").ends_with(SLIM_MARK), "{st}");
                }
                polls += 1;
            }
        }
        assert!(polls == 900 && evicted > 5 && patched > 500, "{polls} polls, {evicted} evicted, {patched} patched records");
    }

    #[test]
    fn a_client_that_does_not_ask_for_slim_gets_every_heavy_field() {
        let cache = StatusCache::default();
        let (agents, jobs) = heavy_lists(1);
        let built = built_of(&cache, agents.clone(), jobs.clone());
        for q in ["", "since=1", "slim=0", "slim=", "slim=true", "have=abc"] {
            let st = parsed(&built, &cache, q);
            assert_eq!((&st["agents"], &st["jobs"]), (&agents, &jobs), "{q}");
            assert!(!st["agents_ver"].as_str().expect("a version").ends_with(SLIM_MARK), "{q}");
        }
    }

    #[test]
    fn one_replacement_exactly() {
        assert_eq!(replace_once(b"{\"a\":null,\"b\":1}", b"\"a\":null", b"\"a\":Infinity"), b"{\"a\":Infinity,\"b\":1}");
        assert!(std::panic::catch_unwind(|| replace_once(b"{}", b"\"a\":null", b"x")).is_err());
    }
}
