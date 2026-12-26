//! The one list of what waits on the user (status `waiting`), and which of its items are new.
//!
//! `web::docs::Docs::waiting_list` puts the list together: the correspondence files' items and the disk and VPN warnings
//! (`web::docs`), then the entries made here: open questions, tree steps and plans, `plan/waiting.jsonl` items and command cards.
//! The page counts and draws from this list, so page and server cannot disagree.
//!
//! `News` keeps in `<state>/waiting_news.json` when each item was first seen, so that the chat line and the push of a new item come
//! once, also past a restart. Questions, disk and VPN warnings have alerts of their own and are left out of it.

use super::docs::view::{items_waiting, tree_waits, Roots};
use crate::cli::ctx::Ctx;
use crate::cmdcard::{desk, Store};
use crate::core::aside::AsideDate;
use crate::core::state::{write_atomic, Mode};
use crate::core::{waititem, Error};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// An item first seen when its own time is older than this is not news; a notice older than this is dropped.
pub const NEWS_S: f64 = 1800.0;
/// An item that left the list is remembered this long, so one that comes back (a file read half written, a folder gone for a
/// moment, put aside and returned) is not announced again.
const FORGET_S: f64 = 7.0 * 86400.0;
const FILE: &str = "waiting_news.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Disk,
    Vpn,
    /// A line under "Waiting on you" in a correspondence.md.
    Item,
    /// An open selector question, or one held for a tap or voice.
    Question,
    /// A tree step with a `wait` and no reply.
    Step,
    /// A planned tree step without an ok.
    Plan,
    /// A line of `plan/waiting.jsonl`.
    WaitItem,
    /// A file of waiting things that cannot be read.
    WaitError,
    /// A command card or desk job that waits for a tap.
    Command,
}

impl Kind {
    /// Whether something else already pushes this to the phone (`push::notify`: questions, low disk, VPN).
    fn alerts_itself(self) -> bool {
        matches!(self, Kind::Disk | Kind::Vpn | Kind::Question)
    }
}

/// One record of the list (the correspondence, disk and VPN records have these fields too).
#[derive(Debug, Serialize)]
pub struct Entry {
    pub kind: Kind,
    pub id: String,
    pub project: String,
    pub project_label: String,
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// The item's own time, seconds since 1970; 0 when its source records none.
    pub t: f64,
    /// Who filed it, where the source records that.
    pub session: Option<String>,
    pub agent: Option<String>,
    pub open_url: Value,
    /// What the page's row shows beside these.
    #[serde(flatten)]
    pub row: Map<String, Value>,
}

impl Entry {
    fn new(kind: Kind, project: &str, id: &str, text: &str) -> Entry {
        // fallback: a project with no label shows its folder name, as the plan rows
        let label = super::labels::project_label(Some(project)).unwrap_or_else(|| project.to_string());
        Entry { kind, id: id.into(), project: project.into(), project_label: label, text: text.into(), options: vec![], t: 0.0, session: None, agent: None, open_url: Value::Null, row: Map::new() }
    }

    /// `row`'s fields `keys`, for the page.
    fn keep(&mut self, row: &Value, keys: &[&str]) {
        for k in keys {
            if let Some(v) = row.get(*k) {
                self.row.insert((*k).into(), v.clone());
            }
        }
    }
}

fn text_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("") // fallback: a record without the field shows it empty
}

fn open_url_of(agents: &[Value], sid: &str) -> Value {
    // fallback: a session with no live agent has no open link
    agents.iter().find(|a| a["id"] == sid).and_then(|a| a.get("open_url")).cloned().unwrap_or(Value::Null)
}

/// One entry per question of each open ask (the status `questions.open`).
pub fn questions(open: &[Value], agents: &[Value]) -> Vec<Entry> {
    let mut out = vec![];
    for x in open {
        let sid = text_of(x, "session");
        // fallback: a session the agents list does not hold has no project
        let project = agents.iter().find(|a| a["id"] == sid).map_or("", |a| text_of(a, "project"));
        // fallback: an ask with no questions list asks nothing
        for (i, q) in x["questions"].as_array().into_iter().flatten().enumerate() {
            let mut e = Entry::new(Kind::Question, project, &format!("{}#{i}", text_of(x, "id")), text_of(q, "question"));
            e.options = q["options"].as_array().into_iter().flatten().filter_map(|o| o.as_str().or_else(|| o["label"].as_str())).map(String::from).collect(); // fallback: a question with no options offers none
            e.t = x["t"].as_f64().unwrap_or(0.0); // fallback: an ask with no time has none
            e.session = Some(sid.to_string());
            e.agent = x["agent"].as_str().map(String::from);
            e.open_url = x["open_url"].clone();
            out.push(e);
        }
    }
    out
}

/// Who filed `e`: the session `sid`, with its shown name and link where known.
fn filed(e: &mut Entry, sid: Option<&str>, agents: &[Value], replaced: Option<&Value>) {
    if let Some(s) = sid.filter(|s| !s.is_empty()) {
        e.session = Some(s.to_string());
        e.agent = super::docs::chat::session_name(Some(s), agents, replaced);
        e.open_url = open_url_of(agents, s);
    }
}

/// Every project's tree steps and plans that wait, and its `plan/waiting.jsonl` items; what was put aside is left out. A project
/// needs no correspondence.md to be listed.
pub fn projects(roots: &Roots, now: f64, agents: &[Value], replaced: Option<&Value>) -> Result<Vec<Entry>, Error> {
    let today = AsideDate::on(now, &crate::core::when::local_zone()).map_err(Error::Parse)?;
    let mut out = vec![];
    let mut aside = vec![];
    for name in &roots.names().0 {
        // fallback: a folder that cannot be looked at has its error on its plan row (`view::snapshot`)
        let Ok(Some(dir)) = roots.doc_dir(name) else { continue };
        for w in tree_waits(&dir.join("plan").join("tree.jsonl"), today, &mut aside) {
            let ask = w.row["ask"] == true;
            let mut e = Entry::new(if ask { Kind::Step } else { Kind::Plan }, name, text_of(&w.row, "id"), &w.text);
            e.options = w.options;
            e.t = w.written.unwrap_or(0.0); // fallback: a step with no `written` has no time of its own
            e.keep(&w.row, &["q", "back", "decides", "rev", "batch"]);
            filed(&mut e, w.filed_by.as_deref(), agents, replaced);
            out.push(e);
        }
        match waititem::load(&dir) {
            Ok(items) => {
                for row in items_waiting(items, today, &mut aside) {
                    let mut e = Entry::new(Kind::WaitItem, name, text_of(&row, "id"), text_of(&row, "title"));
                    e.t = row["t"].as_f64().unwrap_or(0.0); // fallback: an item always has its time
                    e.keep(&row, &["url", "file", "reaches_others", "back"]);
                    e.row.insert("act".into(), row["kind"].clone());
                    filed(&mut e, row["filed_by"].as_str(), agents, replaced);
                    out.push(e);
                }
            }
            Err(why) => out.push(Entry::new(Kind::WaitError, name, waititem::FILE, &why)),
        }
    }
    Ok(out)
}

/// The command cards and desk jobs that wait for a tap. A card already tapped (`armed`: it waits for its condition) does not.
pub fn commands(ctx: &Ctx, jobs: &[Value], agents: &[Value], replaced: Option<&Value>) -> Vec<Entry> {
    let mut out = vec![];
    let broken = |id: &str, why: String| Entry::new(Kind::WaitError, "", id, &why);
    match Store::of(ctx).records(crate::core::when::now()) {
        Ok(cards) => {
            for c in cards.iter().filter(|c| c["status"] == "ready" && c["armed"].is_null()) {
                // fallback: a card of no folder, or of one outside every project root, belongs to no project
                let project = Some(text_of(c, "dir")).filter(|d| !d.is_empty()).and_then(|d| crate::cli::register::project_of_dir(ctx, Path::new(d)).ok().flatten()).unwrap_or_default();
                let mut e = Entry::new(Kind::Command, &project, text_of(c, "id"), text_of(c, "title"));
                e.t = c["created"].as_f64().unwrap_or(0.0); // fallback: a card always has its time
                filed(&mut e, c["session"].as_str(), agents, replaced);
                out.push(e);
            }
        }
        Err(err) => out.push(broken("command_cards", format!("The command cards cannot be read: {}", err.msg))),
    }
    for j in jobs.iter().filter(|j| j["state"] == "held") {
        match ctx.state.read_job_opt(text_of(j, "id")) {
            Ok(Some(rec)) => {
                if !rec.get(desk::KEY).is_some_and(Value::is_object) {
                    continue;
                }
                let s = |k: &str| rec.str(k).unwrap_or(""); // fallback: a record without the field shows it empty
                let what = [s("why"), s("name")].into_iter().find(|t| !t.is_empty()).unwrap_or(rec.id()); // fallback: a job with neither goes by its ID, as its card
                let mut e = Entry::new(Kind::Command, s("project"), rec.id(), what);
                e.t = rec.submitted();
                filed(&mut e, rec.str("session"), agents, replaced);
                out.push(e);
            }
            Ok(None) => {} // fallback: a job pruned since the sample waits for nothing
            Err(err) => out.push(broken(text_of(j, "id"), format!("A held job cannot be read: {err}"))),
        }
    }
    out
}

/// Each session's share of the list: the ids it filed, as `user_waits` of its agent (`waits_on` is the jobs it waits for).
pub fn mark_agents(agents: &mut [Value], list: &[Value]) {
    for a in agents {
        let ids: Vec<Value> = list.iter().filter(|w| w["session"].is_string() && w["session"] == a["id"]).map(|w| w["id"].clone()).collect();
        a["user_waits"] = Value::Array(ids);
    }
}

/// A new item to tell the user of (status `wait_notices`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    /// kind, project, id and a hash of the text.
    pub key: String,
    pub kind: Kind,
    pub project: String,
    pub project_label: String,
    pub session: Option<String>,
    pub text: String,
    /// When it was first seen.
    pub t: f64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
struct Seen {
    since: f64,
    gone: Option<f64>,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Clone)]
struct Record {
    seen: BTreeMap<String, Seen>,
    notices: Vec<Notice>,
}

pub struct News {
    path: PathBuf,
    rec: Record,
    /// No file yet: what is already there with no time of its own is not news.
    first: bool,
}

fn key_of(w: &Value) -> String {
    format!("{}|{}|{}|{}", text_of(w, "kind"), text_of(w, "project"), text_of(w, "id"), super::docs::util::sha1_n(text_of(w, "text"), 8))
}

impl News {
    pub fn load(state: &Path) -> Result<News, Error> {
        let path = state.join(FILE);
        let (rec, first) = match std::fs::read_to_string(&path) {
            Ok(t) => (serde_json::from_str(&t).map_err(|e| Error::Record(format!("{}: {e}", path.display())))?, false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Record::default(), true),
            Err(e) => return Err(Error::io("read", &path, e)),
        };
        Ok(News { path, rec, first })
    }

    /// Give a record of the list the time it was first seen (`since`).
    pub fn date(&self, w: &mut Value) {
        if let Some(s) = self.rec.seen.get(&key_of(w)) {
            w["since"] = json!(s.since);
        }
    }

    /// Take in the whole list as it is at `now`, and keep what is new.
    pub fn note(&mut self, list: &[Value], now: f64) -> Result<(), Error> {
        let before = self.rec.clone();
        let mut here = HashSet::new();
        for w in list {
            let kind = Kind::deserialize(&w["kind"]).map_err(|e| Error::Other(format!("a waiting record has no known kind ({e}): {w}")))?;
            if kind.alerts_itself() {
                continue;
            }
            let key = key_of(w);
            here.insert(key.clone());
            if let Some(s) = self.rec.seen.get_mut(&key) {
                s.gone = None;
                continue;
            }
            self.rec.seen.insert(key.clone(), Seen { since: now, gone: None });
            // fallback: an item with no time of its own is as old as its first sight, except before the first file
            let age = w["t"].as_f64().filter(|t| *t > 0.0).map_or(if self.first { f64::INFINITY } else { 0.0 }, |t| now - t);
            if age <= NEWS_S {
                let owned = |k: &str| text_of(w, k).to_string();
                self.rec.notices.push(Notice { key, kind, project: owned("project"), project_label: owned("project_label"), session: w["session"].as_str().map(String::from), text: owned("text"), t: now });
            }
        }
        for (k, s) in self.rec.seen.iter_mut() {
            if !here.contains(k) && s.gone.is_none() {
                s.gone = Some(now);
            }
        }
        self.rec.seen.retain(|_, s| s.gone.is_none_or(|g| now - g <= FORGET_S));
        self.rec.notices.retain(|n| now - n.t <= NEWS_S);
        if self.first || self.rec != before {
            write_atomic(&self.path, serde_json::to_string(&self.rec).expect("JSON serialises").as_bytes(), Mode::Secret)?;
            self.first = false;
        }
        Ok(())
    }

    /// The notices still fresh at `now`.
    pub fn recent(&self, now: f64) -> Vec<Notice> {
        self.rec.notices.iter().filter(|n| now - n.t <= NEWS_S).cloned().collect()
    }
}
