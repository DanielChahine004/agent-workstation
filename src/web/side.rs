//! The versions of the side routes' answers, carried by the status (`session_go_ver`, `nodes_ver`, `voice_acts_ver`, `commands_ver`, `reviews_ver`, `people_ver`),
//! so the page fetches such a route only when its answer changed. A version is a hash of the inputs of the answer the page draws; it
//! is null where that cannot be told cheaply (something waits on the route, or an input cannot be read), and the page then polls the
//! route as it did. A build costs one `stat` per input file or folder; a file is read only when its `stat` changed.

use super::{assets::sha1_hex, voice_act, App};
use crate::cmdcard::{self, desk, run};
use crate::gocard;
use serde_json::{json, Map, Value};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A file or folder changed less than this ago is read again at the next build: two writes within one tick of the file system's
/// clock can leave the same stamp.
const SETTLE_S: f64 = 2.0;

/// How long the listing of the review folder is held.
const REVIEW_DIR_S: f64 = 2.0;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct Stamp {
    ino: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    len: u64,
}

fn stamp(p: &Path) -> Result<Option<Stamp>, String> {
    match std::fs::metadata(p) {
        Ok(m) => Ok(Some(Stamp { ino: m.ino(), mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(), ctime_ns: m.ctime() * 1_000_000_000 + m.ctime_nsec(), len: m.len() })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
    }
}

/// What was last read from a file or folder, held while its stamp stands.
struct Kept<T>(Option<(Option<Stamp>, T)>);

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Kept(None)
    }
}

impl<T: Clone> Kept<T> {
    fn get(&mut self, p: &Path, now: f64, read: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let s = stamp(p)?;
        if let Some((k, v)) = &self.0 {
            if *k == s {
                return Ok(v.clone());
            }
        }
        let v = read()?;
        let settled = s.is_none_or(|s| now - s.ctime_ns as f64 / 1e9 > SETTLE_S);
        self.0 = settled.then(|| (s, v.clone()));
        Ok(v)
    }
}

#[derive(Default)]
pub struct Versions {
    sessions: Kept<Vec<Value>>,
    acts_live: Kept<bool>,
    runs: Kept<Vec<Value>>,
    cards: Kept<Vec<Value>>,
    /// The review folder's stamp and when it was taken: the folder may be on a slow disk, so it is listed every [`REVIEW_DIR_S`].
    review_files: Option<(f64, String)>,
    people: Kept<(String, usize)>,
    /// The causes already logged, by field.
    said: std::collections::HashMap<&'static str, String>,
}

fn hash(v: &impl serde::Serialize) -> String {
    sha1_hex(&[&serde_json::to_vec(v).expect("JSON serialises")])[..12].to_string()
}

/// `GET /api/session-go`: the records as the route's sweep at `now` leaves them, the Claude binaries' folder, the new-session folder.
fn session_go(c: &mut Versions, app: &App, now: f64) -> Result<Option<String>, String> {
    let store = gocard::Store { paths: &app.go_paths };
    let records = c.sessions.get(&store.file(), now, || store.load().map_err(|e| e.msg))?;
    // the version the route names comes from the file names and modes in this folder: a `chmod` shows in a file's own ctime
    let dir = &app.go_paths.cli_dir;
    // None: no such folder, which the answer words otherwise than an empty one
    let cli: Option<Vec<(String, Option<Stamp>)>> = match std::fs::read_dir(dir) {
        Ok(rd) => {
            let mut cli = vec![];
            for e in rd {
                let e = e.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
                cli.push((e.file_name().to_string_lossy().into_owned(), stamp(&e.path())?));
            }
            cli.sort_by(|a: &(String, Option<Stamp>), b| a.0.cmp(&b.0));
            Some(cli)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot list {}: {e}", dir.display())),
    };
    Ok(Some(hash(&(gocard::Store::sweep(records, now).0, cli, &app.go_paths.new_dir))))
}

/// `GET /api/cluster/nodes`: the machine list, the label, the sampler's file.
fn nodes(app: &App) -> Result<Option<String>, String> {
    let nodes = app.nodes.read().expect("the nodes list lock").clone();
    let file = if nodes.is_empty() { None } else { stamp(&app.ctx.state.dir().join("cluster_nodes.json"))? };
    // the whole stamp: a `chmod` alone, after which the route cannot read the file, shows in the ctime
    Ok(Some(hash(&(nodes, &app.ctx.cfg.cluster_label, file))))
}

/// `GET /api/voice-acts`: null while an act waits or runs (its card holds job states and times), else the recent runs.
fn voice_acts(c: &mut Versions, app: &App, now: f64) -> Result<Option<String>, String> {
    let store = super::connector::Store::new(app.ctx.state.dir());
    if c.acts_live.get(&voice_act::pending_dir(&store), now, || voice_act::any_live(&store))? {
        return Ok(None);
    }
    let runs = c.runs.get(&voice_act::runs_file(&store), now, || voice_act::stored_runs(&store))?;
    Ok(Some(hash(&voice_act::recent_of(runs, now))))
}

/// `GET /api/commands`: null while a card is ready or running, or a desk job waits or runs (they show running jobs, taps, scripts and a
/// growing log), else the ended cards and desk jobs still kept and their sessions' names. `status` is the build: its `jobs` and `agents`.
fn commands(c: &mut Versions, app: &App, status: &Map<String, Value>, now: f64) -> Result<Option<String>, String> {
    let store = cmdcard::Store::of(&app.ctx);
    let mut cards = c.cards.get(&store.file(), now, || store.load().map_err(|e| e.msg))?;
    cards.retain(|r| !cmdcard::expired(r, now));
    if cards.iter().any(|r| !matches!(r["status"].as_str(), Some("done" | "failed" | "dismissed"))) {
        return Ok(None);
    }
    // the desk jobs in view
    let desk_jobs: Vec<&Value> = status["jobs"].as_array().expect("jobs is a list").iter().filter(|j| j[desk::KEY].is_object() && desk::in_view(j["state"].as_str().unwrap_or(""), j["ended"].as_f64(), now)).collect(); // fallback: a record with no state is in no view
    let waits = desk_jobs.iter().any(|j| desk::open(j["state"].as_str().unwrap_or(""))); // fallback: a record with no state has ended
    if waits {
        return Ok(None);
    }
    // of an ended desk job the card shows its record and the first line of its log
    let mut logs: Vec<Option<Stamp>> = vec![];
    for j in &desk_jobs {
        logs.push(stamp(&app.ctx.state.log_path(j["id"].as_str().ok_or("a job with no id")?))?);
    }
    let agents = status.get("agents").and_then(Value::as_array);
    let name = |r: &Value| agents.into_iter().flatten().find(|a| r["session"].is_string() && a["id"] == r["session"]).map(|a| &a["name"]); // fallback: no agent list means no card's session has a name, as in the route
    let names: Vec<Option<&Value>> = cards.iter().chain(desk_jobs.iter().copied()).map(name).collect();
    // whether a card's output is there to link to (`has_output`): one stat per kept card
    let outputs: Vec<bool> = cards.iter().map(|r| run::kept(&store.log(r["id"].as_str().unwrap_or(""))).is_file()).collect(); // fallback: a card without an id has no output file, as in the route
    // the dismissed desk jobs, which leave the view
    let hidden = stamp(&app.ctx.state.dir().join(super::commands::HIDDEN_FILE))?;
    Ok(Some(hash(&(&cards, desk_jobs, logs, names, outputs, hidden))))
}

/// `GET /api/reviews` and `GET /api/review/<name>`: the review files (listed every 2 s) and the records of the state folder (at every build,
/// so a tap shows at once).
fn reviews(c: &mut Versions, app: &App, now: f64) -> Result<Option<String>, String> {
    let store = crate::review::store::Store::of(&app.ctx);
    let files = match &c.review_files {
        Some((t, s)) if (0.0..REVIEW_DIR_S).contains(&(now - t)) => s.clone(),
        _ => {
            let s = store.files_stamp()?;
            c.review_files = Some((now, s.clone()));
            s
        }
    };
    Ok(Some(hash(&(files, store.records_stamp()?))))
}

/// `GET /api/people`: the answer, and beside its version the count of points still to raise (the Apps tile's number).
fn people(c: &mut Versions, app: &App, now: f64) -> Result<(String, usize), String> {
    let dir = app.ctx.state.dir();
    c.people.get(&dir.join(crate::core::people::FILE), now, || {
        let book = crate::core::people::load(dir)?;
        Ok((hash(&super::people::answer(&book)), book.open_count()))
    })
}

/// Put the versions into the status `v`, and the People page's open count.
pub(super) fn insert(cache: &std::sync::Mutex<Versions>, app: &App, v: &mut Map<String, Value>, now: f64) {
    let c = &mut *cache.lock().expect("side versions lock");
    let people = people(c, app, now);
    // null when the book cannot be read: the tile shows no number and the page's route says why
    v.insert("people_open".into(), json!(people.as_ref().ok().map(|p| p.1))); // fallback: not silent: the same error is logged under people_ver below
    let each = [
        ("people_ver", people.map(|p| Some(p.0))),
        ("session_go_ver", session_go(c, app, now)),
        ("nodes_ver", nodes(app)),
        ("voice_acts_ver", voice_acts(c, app, now)),
        ("commands_ver", commands(c, app, v, now)),
        ("reviews_ver", reviews(c, app, now)),
    ];
    for (key, ver) in each {
        let ver = match ver {
            Ok(ver) => {
                c.said.remove(key);
                json!(ver)
            }
            // fallback: not silent: the page polls the route, which shows the cause; the log gets it once
            Err(why) => {
                if c.said.get(key) != Some(&why) {
                    eprintln!("job serve: status: {key}: {why}");
                    c.said.insert(key, why);
                }
                Value::Null
            }
        };
        v.insert(key.into(), ver);
    }
}
