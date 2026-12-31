//! Where the projects' correspondence.md files are, and the rows of the status key `plan_docs` (job.py `DOC_EXTRA`/`doc_extras`,
//! `doc_dir`, `DocView`, `doc_img_stamps`, `session_homes`).

use crate::core::batch;
use crate::core::aside::{Aside, AsideDate};
use crate::core::tree;
use crate::core::waititem;
use super::files::{doc_read, DocError};
use super::text::{doc_lines, head_of, session_marker};
use super::track::{DocTrack, Visual, WaitingDone};
use super::util::{is_printable, sha1_n};
use crate::core::config::Config;
use crate::core::fallback;
use crate::core::Error;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the scan of the `~/opt` and Windows-side project folders is trusted.
const EXTRAS_TTL: Duration = Duration::from_secs(60);

/// A file's change key: changes when the file is replaced (inode), edited (mtime, size) or its permissions change (ctime).
pub type DocKey = (u64, i64, i64, u64);

pub fn doc_key(m: &std::fs::Metadata) -> DocKey {
    (m.ino(), m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec(), m.len())
}

/// The change stamp of a photo: `format(mtime_ns ^ (size << 20) ^ ino, "x")[-10:]`, so the page can put it in the photo's address and
/// never show a cached old copy.
pub fn stamp(m: &std::fs::Metadata) -> String {
    let ns = (m.mtime() * 1_000_000_000 + m.mtime_nsec()) as u64;
    let h = format!("{:x}", ns ^ (m.len() << 20) ^ m.ino());
    h[h.len().saturating_sub(10)..].to_string()
}

/// `name -> (folder, is under ~/opt)`.
pub type Extras = BTreeMap<String, (PathBuf, bool)>;
/// `(folder, cause)` of each project root that could not be listed: the other roots are still served, and the status names this one.
pub type Problems = Vec<(String, String)>;

/// The project folders: `project_roots` one level down, then the `~/opt` and Windows-side folders that have a correspondence.md.
pub struct Roots {
    code: Vec<PathBuf>,
    opt: PathBuf,
    win: Option<PathBuf>,
    extras: Mutex<Option<(Instant, Extras, Problems)>>,
}

fn list(dir: &Path) -> Result<Vec<String>, Error> {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        // a folder that is not there holds no projects (a fresh install has no ~/opt or Windows side)
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(Error::io("list", dir, e)),
    };
    let mut out = vec![];
    for e in rd {
        out.push(e.map_err(|e| Error::io("list", dir, e))?.file_name().to_string_lossy().into_owned());
    }
    Ok(out)
}

impl Roots {
    pub fn new(cfg: &Config) -> Roots {
        Roots { code: cfg.project_roots.clone(), opt: cfg.opt_root.clone(), win: cfg.win_code.clone(), extras: Mutex::new(None) }
    }

    pub fn code(&self) -> &[PathBuf] {
        &self.code
    }

    pub fn win(&self) -> Option<&Path> {
        self.win.as_deref()
    }

    pub fn opt(&self) -> &Path {
        &self.opt
    }

    fn in_code(&self, n: &str) -> bool {
        self.code.iter().any(|c| c.join(n).exists())
    }

    /// The `~/opt` and Windows-side projects that have a correspondence.md (each rescanned at most once a minute; a `~/Code` name
    /// wins a clash): `name -> (folder, is under ~/opt)`. A `~/opt` folder counts only with a `.git` folder (a worktree has a `.git`
    /// file: left out).
    pub fn extras(&self) -> Extras {
        self.scan_extras().0
    }

    fn scan_extras(&self) -> (Extras, Problems) {
        let mut g = self.extras.lock().expect("extras lock");
        if let Some((t, m, p)) = &*g {
            if t.elapsed() < EXTRAS_TTL {
                return (m.clone(), p.clone());
            }
        }
        let mut found: Extras = BTreeMap::new();
        let mut problems: Problems = vec![];
        // a correspondence.md that is there but not a plain file (or cannot be looked at) still makes the project, so its row says why
        let has_plan = |d: &Path| !matches!(std::fs::symlink_metadata(d.join("correspondence.md")), Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory));
        if let Some(w) = &self.win {
            match list(w) {
                Ok(names) => {
                    for n in names {
                        if is_printable(&n) && !n.starts_with('.') && has_plan(&w.join(&n)) && !self.in_code(&n) {
                            found.insert(n.clone(), (w.join(&n), false));
                        }
                    }
                }
                Err(e) => problems.push((w.display().to_string(), e.to_string())),
            }
        }
        match list(&self.opt) {
            Ok(names) => {
                for n in names {
                    let d = self.opt.join(&n);
                    if is_printable(&n) && !n.starts_with('.') && has_plan(&d) && d.join(".git").is_dir() && !self.in_code(&n) {
                        found.insert(n, (d, true));
                    }
                }
            }
            Err(e) => problems.push((self.opt.display().to_string(), e.to_string())),
        }
        *g = Some((Instant::now(), found.clone(), problems.clone()));
        (found, problems)
    }

    /// Every name that may hold a plan: the entries of the project roots and the extras, sorted; and each root that could not be listed.
    pub fn names(&self) -> (Vec<String>, Problems) {
        let mut all: BTreeSet<String> = BTreeSet::new();
        let mut problems: Problems = vec![];
        for c in &self.code {
            match list(c) {
                Ok(n) => all.extend(n),
                Err(e) => problems.push((c.display().to_string(), e.to_string())),
            }
        }
        let (extras, p) = self.scan_extras();
        all.extend(extras.into_keys());
        problems.extend(p);
        (all.into_iter().collect(), problems)
    }

    /// `<project root>/<name>` (or the extras folder of that name) if it is a real project folder whose correspondence.md may be shown,
    /// else None. A `.git` file marks a worktree, whose plan belongs to the main folder; a `.git` folder or none is fine.
    pub fn doc_dir(&self, name: &str) -> Result<Option<PathBuf>, Error> {
        if name.is_empty() || !is_printable(name) || name.contains('/') || name.starts_with('.') {
            return Ok(None);
        }
        let d = match self.extras().get(name) {
            Some((d, _)) => d.clone(),
            // fallback: a folder that cannot be looked at is not that project, as Python
            None => match self.code.iter().map(|c| c.join(name)).find(|p| p.symlink_metadata().is_ok()) {
                Some(p) => p,
                None => return Ok(None), // a name in no root is no project
            },
        };
        match std::fs::symlink_metadata(&d) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(None),
            // fallback: a project folder that does not exist is no project, as Python
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
            Err(e) => return Err(Error::io("stat", &d, e)),
        }
        match std::fs::symlink_metadata(d.join(".git")) {
            Ok(m) if m.file_type().is_file() => Ok(None),
            Ok(_) => Ok(Some(d)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(d)),
            Err(e) => Err(Error::io("stat", &d.join(".git"), e)),
        }
    }

    /// The project key `projects_in` gives: `opt/<name>` for a folder under `~/opt`.
    pub fn key_of(&self, name: &str) -> String {
        if self.extras().get(name).is_some_and(|e| e.1) { format!("opt/{name}") } else { name.to_string() }
    }
}

static OPT_NAMES: Mutex<Option<(Instant, BTreeSet<String>)>> = Mutex::new(None);

/// Is `name` a folder under `~/opt` (or a Windows-side folder) that has a correspondence.md? The job rows show such a folder as the
/// project of a job run in it (job.py `project_now`). The scan is kept for a minute for the whole process.
pub fn is_opt_project(cfg: &Config, name: &str) -> bool {
    let mut g = OPT_NAMES.lock().expect("opt names lock");
    if !g.as_ref().is_some_and(|(t, _)| t.elapsed() < EXTRAS_TTL) {
        let (m, problems) = Roots::new(cfg).scan_extras();
        // a folder that cannot be listed names no projects; the failure is logged and counted
        for (dir, why) in problems {
            crate::core::fallback::used_once(&dir, "project folders under ~/opt", why, "no project names from that folder");
        }
        let names: BTreeSet<String> = m.into_keys().collect();
        *g = Some((Instant::now(), names));
    }
    g.as_ref().is_some_and(|(_, n)| n.contains(name))
}

/// The session ids that own a heading of this correspondence.md (`<!-- session: id -->` directly under a heading).
pub fn doc_session_ids(text: &str) -> BTreeSet<String> {
    let l = doc_lines(text);
    (1..l.len()).filter(|&i| head_of(&l[i - 1]).is_some()).filter_map(|i| session_marker(&l[i])).collect()
}

/// The photo links of a text: `(file)` of each `![..](plan/<file>)` outside a code span, unquoted, in order, once each.
fn image_files(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for c in rx!(r"(`[^`]+`)|!\[[^\]]*\]\(plan/([^()/\s]+)\)").captures_iter(text) {
        let Some(f) = c.get(2) else { continue };
        let f = super::util::unquote_lossy(f.as_str());
        if f.is_empty() || out.contains(&f) || f.starts_with('.') || super::text::doc_type(&super::text::ext_of(&f)).is_none() {
            continue;
        }
        out.push(f);
    }
    out
}

/// `{file: stamp}` of each plan/ file the text links: the stamp changes when the file is replaced or edited ("" if it is missing).
pub fn doc_img_stamps(d: &Path, text: &str) -> Result<Map<String, Value>, Error> {
    let mut out = Map::new();
    for f in image_files(text) {
        let p = d.join("plan").join(&f);
        let s = match std::fs::symlink_metadata(&p) {
            Ok(m) => stamp(&m),
            // fallback: a photo that does not exist has an empty stamp, as Python
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => String::new(),
            // a photo that cannot be looked at gets an empty stamp, as Python (`except (OSError, ValueError)`): named and counted once, and
            // every other project and photo still shows
            Err(e) => {
                fallback::used_once(&p.display().to_string(), "plan photo stamp", Error::io("stat", &p, e), "an empty stamp for that photo");
                String::new()
            }
        };
        out.insert(f, json!(s));
    }
    Ok(out)
}

struct Cached {
    key: DocKey,
    tv: (u64, String),
    row: Value,
}

pub struct ViewState {
    pub ver: String,
    /// The rows the version was made from.
    prev: Vec<Value>,
    cache: HashMap<String, Cached>,
}

impl Default for ViewState {
    fn default() -> Self {
        ViewState { ver: sha1_n("[]", 12), prev: vec![], cache: HashMap::new() }
    }
}

/// What a snapshot needs from the rest of the docs part.
pub struct ViewEnv<'a> {
    pub cfg: &'a crate::core::config::Config,
    pub roots: &'a Roots,
    pub track: &'a DocTrack,
    pub done: &'a WaitingDone,
    /// The report-only picture check of a plan (job.py `doc_visual`).
    pub visual: &'a dyn Fn(&str) -> Visual,
    /// Why the picture check does not run (a preview), served in each row's `visual_check`; None when it runs or none is configured.
    pub visual_off: Option<&'a str>,
    pub now: f64,
}

/// A row for a project whose plan cannot be looked at: its error, no text, no sections.
fn error_row(name: &str, msg: &str) -> Value {
    // fallback: a project with no label shows its name, as Python
    let label = crate::web::labels::project_label(Some(name)).unwrap_or_else(|| name.to_string());
    json!({"name": name, "label": label, "ver": null, "text": null, "error": msg, "sv": sha1_n(&super::util::py_dumps(&json!([[], []]), false), 8), "secs": [], "chg": [], "waiting": []})
}

fn row_str<'a>(r: &'a Value, k: &str) -> &'a str {
    r.get(k).and_then(Value::as_str).expect("a row has this text")
}

/// The rows of every project's correspondence.md for `/api/status`, sorted by name. A file is read again only when its key changes,
/// and the version is hashed again only when a row changes. An unreadable plan has `ver` and `text` null and its `error`.
pub fn snapshot(st: &mut ViewState, env: &ViewEnv) -> Result<(String, Vec<Value>), Error> {
    let (names, root_problems) = env.roots.names();
    let mut new: HashMap<String, Cached> = HashMap::new();
    let mut out: Vec<Value> = vec![];
    let done_ver = env.done.version()?;
    for name in &names {
        // a folder or plan that cannot even be looked at is a row that says why (Python left such a project out without a word)
        let d = match env.roots.doc_dir(name) {
            Ok(Some(d)) => d,
            Ok(None) => continue,
            Err(e) => {
                out.push(error_row(name, &format!("the project folder can't be read ({e})")));
                continue;
            }
        };
        let md = match std::fs::symlink_metadata(d.join("correspondence.md")) {
            Ok(m) => m,
            // fallback: a project with no correspondence.md has no plan row, as Python
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => continue,
            Err(e) => {
                out.push(error_row(name, &format!("correspondence.md can't be read ({})", super::util::strerror(&e))));
                continue;
            }
        };
        if !md.file_type().is_file() {
            let what = if md.file_type().is_symlink() { "a link" } else if md.file_type().is_dir() { "a folder" } else { "not a plain file" };
            out.push(error_row(name, &format!("correspondence.md is not a regular file ({what})")));
            continue;
        }
        let key = doc_key(&md);
        let was = st.cache.get(name);
        let tv_now = (env.track.version(name), done_ver.clone());
        let (tv, mut row) = match was {
            Some(w) if w.key == key && w.tv == tv_now => (w.tv.clone(), w.row.clone()),
            _ => {
                let mut row = if let Some(w) = was.filter(|w| w.key == key) {
                    // only the tracker moved on: no new read
                    let mut m = w.row.as_object().expect("a row is an object").clone();
                    for k in ["secs", "chg", "sv", "waiting"] {
                        m.remove(k);
                    }
                    Value::Object(m)
                } else {
                    let mut m = Map::new();
                    m.insert("name".into(), json!(name));
                    // fallback: a project with no label shows its name, as Python
                    m.insert("label".into(), json!(crate::web::labels::project_label(Some(name)).unwrap_or_else(|| name.clone())));
                    m.insert("ver".into(), Value::Null);
                    m.insert("text".into(), Value::Null);
                    m.insert("error".into(), Value::Null);
                    match doc_read(&d) {
                        Ok((raw, text, _)) => {
                            m.insert("ver".into(), json!(super::util::sha256_hex(&raw)[..16]));
                            m.insert("text".into(), json!(text));
                            env.track.update(name, Some(&d), &text, md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9, env.now);
                        }
                        Err(DocError { msg, .. }) => {
                            m.insert("error".into(), json!(msg));
                        }
                    }
                    Value::Object(m)
                };
                let tv = (env.track.version(name), done_ver.clone());
                let text = row["text"].as_str().map(String::from);
                let (secs, chg) = match &text {
                    Some(t) => {
                        let v = env.track.view(name, t, &(env.visual)(t));
                        (v.rows, v.chg)
                    }
                    None => (vec![], vec![]),
                };
                let m = row.as_object_mut().expect("a row is an object");
                m.insert("sv".into(), json!(sha1_n(&super::util::py_dumps(&json!([secs, chg]), false), 8)));
                m.insert("secs".into(), json!(secs));
                m.insert("chg".into(), json!(chg));
                let label = row_str(&Value::Object(m.clone()), "label").to_string();
                if let Some(why) = env.visual_off {
                    m.insert("visual_check".into(), json!(why));
                }
                // fallback: a plan that cannot be read has no waiting items, and its row says why
                m.insert("waiting".into(), json!(match &text { Some(t) => env.track.waiting(name, &label, t, &env.done.ids()?), None => vec![] }));
                (tv, row)
            }
        };
        // a photo can be replaced without the text changing
        let imgs = doc_img_stamps(&d, row["text"].as_str().unwrap_or(""))?; // fallback: an unreadable plan links no photos
        let m = row.as_object_mut().expect("a row is an object");
        // fallback: a row with no photo map has an empty one, as Python
        if Value::Object(imgs.clone()) != m.get("imgs").cloned().unwrap_or_else(|| json!({})) {
            m.insert("imgs".into(), Value::Object(imgs));
        }
        // a project page can appear without the plan changing
        let has_page = d.join("plan").join("page.json").is_file();
        if has_page != m.get("page").is_some_and(|p| p == &json!(true)) {
            if has_page {
                m.insert("page".into(), json!(true));
            } else {
                m.remove("page");
            }
        }
        // a decision tree can appear without the plan changing: its card gets the "Decision tree" button
        let has_tree = d.join("plan").join("tree.jsonl").is_file();
        if has_tree != m.get("tree").is_some_and(|p| p == &json!(true)) {
            if has_tree {
                m.insert("tree".into(), json!(true));
            } else {
                m.remove("tree");
            }
        }
        // a project's overview page: its card gets the "Overview" button, with the file's time
        match super::overview::listing(&d) {
            Some(o) => {
                m.insert("overview".into(), o);
            }
            None => {
                m.remove("overview");
            }
        }
        // the tree's steps that wait on the user (an unanswered `wait`, a plan not yet approved): the card's "waiting" pill counts them with the file's items
        // what the user put aside is left out of both lists and listed under `aside`; a date that has come needs no write
        let today = AsideDate::on(env.now, &crate::core::when::local_zone()).map_err(Error::Parse)?;
        let mut aside: Vec<Value> = vec![];
        match waititem::load(&d) {
            Ok(items) => {
                let items = items_waiting(items, today, &mut aside);
                if items.is_empty() {
                    m.remove("wait_items");
                } else {
                    m.insert("wait_items".into(), json!(items));
                }
                m.remove("wait_items_error");
            }
            Err(why) => {
                m.remove("wait_items");
                m.insert("wait_items_error".into(), json!(why));
            }
        }
        let steps: Vec<Value> = if has_tree { tree_waits(&d.join("plan").join("tree.jsonl"), today, &mut aside).into_iter().map(|w| w.row).collect() } else { vec![] };
        if steps.is_empty() {
            m.remove("tree_wait");
            m.remove("tree_steps");
        } else {
            m.insert("tree_wait".into(), json!(steps.len()));
            m.insert("tree_steps".into(), json!(steps)); // the Map's "waiting on you" list
        }
        if aside.is_empty() {
            m.remove("aside");
        } else {
            m.insert("aside".into(), json!(aside));
        }
        // when the tree was last edited: the card's "last changed" time counts it with the file's sections
        // fallback: a tree file that just went, or cannot be read, has no time; the map shows a read error
        match std::fs::metadata(d.join("plan").join("tree.jsonl")).ok().filter(|_| has_tree) {
            Some(t) => {
                m.insert("tree_t".into(), json!(t.mtime() as f64 + t.mtime_nsec() as f64 / 1e9));
            }
            None => {
                m.remove("tree_t");
            }
        }
        loop_fields(env.cfg, &d, m);
        out.push(row.clone());
        new.insert(name.clone(), Cached { key, tv, row });
    }
    // a project root that cannot be listed is a row of its own; the other roots are served
    for (dir, why) in &root_problems {
        out.push(error_row(dir, &format!("the project folder can't be listed ({why})")));
    }
    if out != st.prev {
        st.ver = sha1_n(&super::util::py_dumps(&Value::Array(out.clone()), true), 12);
        st.prev = out.clone();
    }
    // a project whose folder is gone everywhere is forgotten (a passing read error keeps it)
    let gone: Vec<String> = env.track.known().into_iter().filter(|n| !names.contains(n) && !env.roots.in_code(n) && !env.roots.win().is_some_and(|w| w.join(n).exists())).collect();
    if !gone.is_empty() {
        env.track.prune(&gone);
    }
    if !env.done.ids()?.is_empty() {
        env.done.prune(&env.track.wait_ids())?;
    }
    st.cache = new;
    Ok((st.ver.clone(), out))
}

/// The loop switch of a card: `objective` when the project's CLAUDE.md allows one, `loop` once it had one.
fn loop_fields(cfg: &crate::core::config::Config, d: &std::path::Path, m: &mut Map<String, Value>) {
    m.remove("objective");
    m.remove("loop");
    // fallback: a project without a usable objective has no switch; `job loop on` names the cause
    if crate::loops::objective(d).is_ok() {
        m.insert("objective".into(), json!(true));
    }
    match crate::loops::web::project_dir(d).and_then(|(name, dir)| crate::loops::web::card(cfg, &name, &dir)) {
        Ok(Some(l)) => {
            m.insert("loop".into(), l);
        }
        Ok(None) => {}
        Err(e) => {
            m.insert("loop".into(), json!({"on": false, "error": e}));
        }
    }
}

/// `{session id: [project key]}` of the projects whose correspondence.md has a heading owned by that session.
type HomesPer = HashMap<String, (DocKey, BTreeSet<String>)>;

#[derive(Default)]
pub struct Homes {
    t: Option<Instant>,
    per: HomesPer,
    map: HashMap<String, Vec<String>>,
}

impl Homes {

    /// Rescanned at most every `every`.
    pub fn get(&mut self, roots: &Roots, every: Duration) -> Result<HashMap<String, Vec<String>>, Error> {
        if self.t.is_some_and(|t| t.elapsed() < every) {
            return Ok(self.map.clone());
        }
        let (mut per, mut out): (HomesPer, HashMap<String, Vec<String>>) = Default::default();
        for name in roots.names().0 {
            // one folder that cannot be looked at owns no heading; its row in the status says why (named and counted here)
            let d = match roots.doc_dir(&name) {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => {
                    fallback::used_once(&name, "session homes", e, "no headings from that project");
                    continue;
                }
            };
            let key = match std::fs::symlink_metadata(d.join("correspondence.md")) {
                Ok(m) => doc_key(&m),
                // fallback: a project with no correspondence.md has no plan row, as Python
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => continue,
                Err(e) => {
                    fallback::used_once(&name, "session homes", Error::io("stat", &d.join("correspondence.md"), e), "no headings from that project");
                    continue;
                }
            };
            let ids = match self.per.get(&name) {
                Some((k, ids)) if *k == key => ids.clone(),
                // a plan that cannot be read owns no heading (its row on the page says why)
                // fallback: a plan that cannot be read owns no heading (its row on the page says why)
                _ => doc_read(&d).map(|(_, t, _)| doc_session_ids(&t)).unwrap_or_default(),
            };
            let pk = roots.key_of(&name);
            for sid in &ids {
                out.entry(sid.clone()).or_default().push(pk.clone());
            }
            per.insert(name, (key, ids));
        }
        *self = Homes { t: Some(Instant::now()), per, map: out.clone() };
        Ok(out)
    }
}

/// The `aside` row of a record that is away on `today`; else None, with the reason it came back when it was put aside.
fn aside_row(a: Option<Aside>, today: AsideDate, kind: &str, id: &str, what: &str) -> (Option<Value>, Option<String>) {
    let Some(a) = a else { return (None, None) };
    if let Some(why) = a.back_reason(today) {
        return (None, Some(why));
    }
    let mut row = json!({"t": kind, "id": id, "what": what});
    match a.until {
        Some(d) => row["until"] = json!(d.label()),
        None => {
            row["when"] = json!(a.when);
            row["watch"] = json!(a.watch);
        }
    }
    (Some(row), None)
}

/// The items that wait on `today`, a returned one marked `back`; those put aside go to `aside`.
pub(crate) fn items_waiting(items: Vec<waititem::Item>, today: AsideDate, aside: &mut Vec<Value>) -> Vec<Value> {
    items
        .into_iter()
        .filter_map(|mut i| {
            let (away, back) = aside_row(i.aside.take(), today, "item", &i.id, &i.title);
            if let Some(row) = away {
                aside.push(row);
                return None;
            }
            let mut row = json!(i);
            if let Some(why) = back {
                row["back"] = json!(why);
            }
            Some(row)
        })
        .collect()
}

/// One tree step that waits on the user: its row on the page, and what the one waiting list (`web::waiting`) says of it.
pub(crate) struct TreeWait {
    pub row: Value,
    /// The `wait` question; for a plan to approve, what it decides, else the plan.
    pub text: String,
    pub options: Vec<String>,
    /// When the step was written (`written`), seconds since 1970.
    pub written: Option<f64>,
    /// The session that set the `wait`; None for a plan to approve and where the step does not say.
    pub filed_by: Option<String>,
}

/// The steps of a tree file that wait on the user (`tree::asks_user`, the same rule as the page's `trWaits`). Read on each status, as
/// the tree flag is; a line that is not JSON counts nothing here (the map names the bad line). Each is `{id, q, ask}`: its question,
/// and whether it asks for an answer rather than a word on its plan; `back` when it was put aside and has returned. A step that is put
/// aside on `today` goes to `aside` instead.
pub(crate) fn tree_waits(path: &std::path::Path, today: AsideDate, aside: &mut Vec<Value>) -> Vec<TreeWait> {
    // fallback: an unreadable file counts no waiting step; the map shows the read error
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        // fallback: a line that is not JSON counts nothing; the map names it
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|o| {
            let has = |k: &str| o.get(k).is_some_and(|v| !v.is_null());
            let step = o.as_object().filter(|s| tree::asks_user(s))?;
            let q = tree::label(step).or_else(|| o["id"].as_str()); // fallback: a step with no wording is named by its id
            // fallback: a bad record hides nothing; the map names the bad line
            let record = step.get("aside").and_then(|v| crate::core::aside::from_value(v).ok());
            // fallback: a step with no id or title is named by the map's error; its row shows empty text
            let (away, back) = aside_row(record, today, "step", o["id"].as_str().unwrap_or_default(), q.unwrap_or_default());
            if let Some(row) = away {
                aside.push(row);
                return None;
            }
            let mut row = json!({"id": o["id"], "q": q, "ask": has("wait")});
            // a plan to approve carries what its row shows, what the tap sends back, and whether the batch tap may take it
            if !has("wait") {
                row["decides"] = o["decides"].clone();
                row["rev"] = json!(batch::rev(step).0);
                row["batch"] = json!(batch::why_not(step).is_none());
            }
            if let Some(why) = back {
                row["back"] = json!(why);
            }
            // fallback: a step with no wording shows its question, as its row does
            let text = ["wait", "decides", "plan"].iter().find_map(|k| o[*k].as_str()).or(q).unwrap_or_default().to_string();
            // fallback: a step with no options offers none
            let options = o["options"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
            // fallback: a step with no `written` has no time of its own
            let written = o["written"].as_str().and_then(|s| s.parse::<jiff::Timestamp>().ok()).map(|t| t.as_second() as f64);
            let filed_by = o["filed_by"].as_str().filter(|_| has("wait")).map(String::from);
            Some(TreeWait { row, text, options, written, filed_by })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    #[test]
    fn a_photo_that_cannot_be_looked_at_has_an_empty_stamp_and_the_other_photos_still_stamp() {
        // job.py `doc_img_stamps` catches (OSError, ValueError) and gives the photo an empty stamp; the review's fixture was a plan/ folder
        // with no search permission, which stopped the status and every project page
        use std::os::unix::fs::PermissionsExt;
        let one = scratch("stamps-one");
        let two = scratch("stamps-two");
        for d in [&one, &two] {
            std::fs::create_dir_all(d.join("plan")).unwrap();
            std::fs::write(d.join("plan/p.png"), b"x").unwrap();
        }
        std::fs::set_permissions(one.join("plan"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let text = "![p](plan/p.png)\n![q](plan/missing.png)";
        let root = std::fs::metadata(one.join("plan/p.png")).is_ok(); // a process that can search any folder shows the file's stamp
        let a = doc_img_stamps(&one, text);
        std::fs::set_permissions(one.join("plan"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let (a, b) = (a.unwrap(), doc_img_stamps(&two, text).unwrap());
        if !root {
            assert_eq!(a["p.png"], "");
        }
        assert_eq!(a["missing.png"], "");
        assert!(!b["p.png"].as_str().unwrap().is_empty(), "the other project's photo has its stamp");
        assert_eq!(b["missing.png"], "");
    }

    #[test]
    fn a_put_aside_date_item_leaves_the_counts_until_its_day_and_returns_marked() {
        let d = scratch("aside-view");
        std::fs::create_dir_all(d.join("plan")).unwrap();
        let day = |s: &str| AsideDate::try_from(s.to_string()).unwrap();
        let aside = r#""aside":{"until":"2027-02-01","at":"2026-12-26T09:00:00+11:00"}"#;
        std::fs::write(d.join("plan/tree.jsonl"), format!("{{\"id\":\"a\",\"wait\":\"May it?\",\"question\":\"May it?\",{aside}}}\n")).unwrap();
        let items = waititem::parse(&format!("{{\"id\":\"i\",\"kind\":\"review\",\"title\":\"Read it\",\"reaches_others\":false,\"t\":1.0,{aside}}}\n")).unwrap();
        for (today, waiting, mark) in [("2027-01-31", 0, None), ("2027-02-01", 1, Some("1 Feb"))] {
            let mut away = vec![];
            let steps: Vec<Value> = tree_waits(&d.join("plan/tree.jsonl"), day(today), &mut away).into_iter().map(|w| w.row).collect();
            let rows = items_waiting(items.clone(), day(today), &mut away);
            assert_eq!((steps.len(), rows.len(), away.len()), (waiting, waiting, 2 - 2 * waiting), "{today}");
            for r in steps.iter().chain(&rows) {
                assert_eq!(r["back"].as_str(), mark, "{today}");
                assert!(r.get("aside").is_none(), "{r}");
            }
        }
    }
}
