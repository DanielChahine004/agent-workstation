//! The Apps tab and the add-on mechanism (spec plan/specs/apps_core.md). An app is one of three things:
//!
//! - a link tile of `apps.json` (config key `apps_json`; Python's file, same keys): a public https address, opened inside the
//!   dashboard when its site allows framing (`embed`), with a preview picture;
//! - an owner's own file, an `apps.json` entry with `file` (`file_app`), served at `/app-file/<slug>`;
//! - a folder app: a folder holding `app.toml` (and usually a page), in `<project>/apps/<name>/` or in the system apps folder
//!   (config key `apps_dir`). Found at each request, so a new folder shows without a rebuild or a restart. `app.toml` may add a page
//!   (served sandboxed at `/apps/<name>/`), a background command (`command` + `run`), a proxied port (`/apps/<name>/api/*`), a
//!   script the dashboard loads (`inject`) and a service worker (`service_worker`, served at `/apps/<name>/sw.js`).
//!
//! Flow of an add-on: the folder is read (`scan`) -> its `app.toml` is checked (`manifest`) -> `GET /api/apps` lists its tile and
//! `GET /api/addons` its inject script -> the page shows the tile, loads the script -> a view mark (page, API call or the viewer's
//! 10 s ping) makes the loop start the command (`run`) -> `/apps/<name>/api/*` reaches the command's port (`proxy`).

pub mod embed;
pub mod file_app;
pub mod manifest;
pub mod proxy;
pub mod run;
pub mod serve;
pub mod shipped;
pub mod supervise;

use crate::core::config::Config;
use crate::core::when;
use file_app::{FileApp, Refused};
use manifest::{Manifest, RunMode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A scan of the folders is reused for this long, so a poll never reads every project twice a second.
const SCAN_TTL: Duration = Duration::from_millis(1500);
const PREVIEW_EVERY_S: f64 = 6.0 * 3600.0;
const PREVIEW_RETRY_S: f64 = 1800.0;
const PREVIEW_TIMEOUT_S: u64 = 900;

/// One `apps.json` entry that makes a tile.
enum Entry {
    Link(Map<String, Value>),
    File(Result<FileApp, Refused>, Map<String, Value>),
}

fn is_file_entry(o: &Map<String, Value>) -> bool {
    o.contains_key("file") || o.contains_key("offline")
}

/// The tile of a file entry. It names the address under the dashboard, never the path on this machine.
fn file_tile(slug: &str, f: Result<FileApp, Refused>, raw: &Map<String, Value>) -> Value {
    let mut t = Map::new();
    t.insert("slug".into(), json!(slug));
    for k in ["name", "group", "note", "icon"] {
        if let Some(v) = raw.get(k) {
            t.insert(k.into(), v.clone());
        }
    }
    t.insert("url".into(), json!(format!("/app-file/{slug}")));
    t.insert("file".into(), json!(true));
    // a refused entry keeps what it asked for, so the phone keeps its stored copy while the entry is mended
    t.insert("offline".into(), json!(raw.get("offline") == Some(&Value::Bool(true))));
    t.insert("folder".into(), json!(false));
    t.insert("img".into(), Value::Null);
    match f.and_then(|f| f.has_scripts()) {
        Ok(true) => {
            t.insert("scripts_off".into(), json!(true));
        }
        Ok(false) => {}
        Err(e) => {
            t.insert("error".into(), json!(e.why()));
            if matches!(e, Refused::Gone(_)) {
                t.insert("missing".into(), json!(true));
            }
        }
    }
    Value::Object(t)
}

/// One app folder.
#[derive(Debug, Clone)]
pub struct FolderApp {
    pub name: String,
    /// The project it belongs to; none for a system app.
    pub project: Option<String>,
    pub dir: PathBuf,
    /// Read from `app.toml`. A project app that declares code is an error (see `scan`).
    pub manifest: Result<Manifest, String>,
}

/// Every app folder: system apps by name, then each project's by project and name. A name used twice, or not an address
/// (`name_ok`), makes an error tile; no folder is hidden. A folder with no valid `app.toml` does not hold its name: a working app
/// of that name elsewhere keeps it. Code runs only from system apps (the user's own apps folder, filled by `job app install`): a
/// project app (a folder of a project repo, which a `git pull` can change) that declares a command, an API, a script or a worker is an
/// error tile.
pub fn scan(apps_dir: &Path, roots: &[PathBuf]) -> Vec<FolderApp> {
    let mut out: Vec<FolderApp> = vec![];
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    let mut add = |project: Option<String>, dir: PathBuf, listing: &mut Vec<FolderApp>| {
        let name = dir.file_name().expect("a folder has a name").to_string_lossy().into_owned();
        // a project folder with the same content as the app that holds this name (its install source, or a clone or worktree of that
        // source) is that app: no tile
        if let (Some(_), Some(other)) = (&project, seen.get(&name)) {
            if same_content(other, &dir) {
                return;
            }
        }
        let manifest = if !manifest::name_ok(&name) {
            Err(format!("the folder name `{name}` is not an app name (lower-case letters, digits, single hyphens, at most 40)"))
        } else if let Some(other) = seen.get(&name) {
            Err(format!("the name `{name}` is also used by {}", other.display()))
        } else {
            manifest::load(&dir).and_then(|m| {
                if project.is_some() && m.is_addon() {
                    return Err(format!("a project app can only show a page (it names {}); to run code, copy it in with `job app install PATH`", m.parts().into_iter().filter(|x| ["command", "api", "inject", "service_worker"].contains(x)).collect::<Vec<_>>().join(", ")));
                }
                seen.insert(name.clone(), dir.clone());
                Ok(m)
            })
        };
        listing.push(FolderApp { name, project, dir, manifest });
    };
    for d in subdirs(apps_dir, &mut out) {
        add(None, d, &mut out);
    }
    for root in roots {
        let mut projects = subdirs(root, &mut out);
        projects.sort();
        for p in projects {
            if p.join(".git").is_file() {
                continue; // a git worktree (its .git is a file) is a build copy of a project, not a project: its apps are its checkout's
            }
            if p.join("apps").join(".install-source").is_file() {
                continue; // the workstation's own source: `job app install` copies its apps in, so they are the installed apps, not tiles
            }
            let label = p.file_name().expect("a folder has a name").to_string_lossy().into_owned();
            for d in subdirs(&p.join("apps"), &mut out) {
                add(Some(label.clone()), d, &mut out);
            }
        }
    }
    out
}

/// What `copy_tree` of `job app install` copies, as one hash: every file but dot names and `__pycache__`, by relative path and bytes.
fn content_hash(dir: &Path) -> Result<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
        for e in std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))? {
            let e = e.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') || n == "__pycache__" {
                continue;
            }
            let path = e.path();
            let t = e.file_type().map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            if t.is_dir() {
                walk(root, &e.path(), out)?;
            } else if t.is_file() {
                out.push((e.path().strip_prefix(root).expect("inside the root").to_string_lossy().into_owned(), e.path()));
            }
        }
        Ok(())
    }
    let mut files = vec![];
    walk(dir, dir, &mut files)?;
    files.sort();
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for (rel, full) in files {
        let b = std::fs::read(&full).map_err(|e| format!("cannot read {}: {e}", full.display()))?;
        ctx.update(&(rel.len() as u64).to_le_bytes());
        ctx.update(rel.as_bytes());
        ctx.update(&(b.len() as u64).to_le_bytes());
        ctx.update(&b);
    }
    Ok(ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// Do the two folders hold the same files, by what `job app install` copies? An unreadable folder is not the same: the clash shows.
fn same_content(installed: &Path, project_dir: &Path) -> bool {
    matches!((content_hash(installed), content_hash(project_dir)), (Ok(x), Ok(y)) if x == y)
}

/// The folders (not hidden ones) inside `dir`, sorted; a missing `dir` has none. Any other read error becomes an error tile.
fn subdirs(dir: &Path, out: &mut Vec<FolderApp>) -> Vec<PathBuf> {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::NotADirectory => return vec![],
        Err(e) => {
            out.push(FolderApp { name: "apps-folder".into(), project: None, dir: dir.to_path_buf(), manifest: Err(format!("cannot read {}: {e}", dir.display())) });
            return vec![];
        }
    };
    // fallback: a folder entry that cannot be read is skipped; the read of the folder itself is checked above
    let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))).collect();
    v.sort();
    v
}

/// Python `app_slugs`: one slug per tile, from its name, unique by a numeric suffix.
pub fn slugs(names: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    names
        .iter()
        .map(|n| {
            let mut base = String::new();
            let mut gap = false;
            for c in n.to_lowercase().chars() {
                if c.is_ascii_lowercase() || c.is_ascii_digit() {
                    if gap && !base.is_empty() {
                        base.push('-');
                    }
                    gap = false;
                    base.push(c);
                } else {
                    gap = true;
                }
            }
            let mut base: String = base.chars().take(40).collect();
            base = base.trim_matches('-').to_string();
            if base.is_empty() {
                base = "app".into();
            }
            let (mut s, mut k) = (base.clone(), 2);
            while !seen.insert(s.clone()) {
                s = format!("{base}-{k}");
                k += 1;
            }
            s
        })
        .collect()
}

pub struct Apps {
    pub apps_dir: PathBuf,
    roots: Vec<PathBuf>,
    apps_json: Option<PathBuf>,
    previews_dir: PathBuf,
    previews_cmd: Option<String>,
    github_owner: Option<String>,
    cache: Mutex<Option<(Instant, Arc<Vec<FolderApp>>)>>,
    marks: Mutex<HashMap<String, f64>>,
    pub run: run::Manager,
    pub embed: embed::Embed,
    previews_at: Mutex<f64>,
    /// Random bytes of this process; the token of each app page is a hash of them, the app's name, folder and kind.
    secret: [u8; 32],
}

/// What an add-on command is told about the core: this program (`JOB_BIN`, so a command can run a subcommand of it) and the address the
/// server really listens on (`JOB_CORE_URL`, so a command can read its `/api/status`; `--port 0` makes the port known only after the bind).
fn core_env(addr: std::net::SocketAddr) -> Vec<(String, String)> {
    let exe = crate::core::exe::to_run().expect("the server is starting from this program");
    let ip = if addr.ip().is_unspecified() { std::net::IpAddr::from([127, 0, 0, 1]) } else { addr.ip() };
    vec![("JOB_BIN".to_string(), exe.display().to_string()), ("JOB_CORE_URL".to_string(), format!("http://{}", std::net::SocketAddr::new(ip, addr.port())))]
}

impl Apps {
    pub fn new(cfg: &Config) -> Apps {
        Apps {
            apps_dir: cfg.apps_dir.clone(),
            roots: cfg.project_roots.clone(),
            apps_json: cfg.apps_json.clone(),
            previews_dir: cfg.app_previews_dir.clone(),
            previews_cmd: cfg.app_previews_cmd.clone(),
            github_owner: cfg.github_owner.clone(),
            cache: Mutex::new(None),
            marks: Mutex::new(HashMap::new()),
            run: run::Manager::new(cfg.state_dir.join("apps"), vec![]),
            embed: embed::Embed::default(),
            previews_at: Mutex::new(0.0),
            secret: {
                let mut b = [0u8; 32];
                crate::core::random::fill(&mut b).expect("the system gives random bytes");
                b
            },
        }
    }

    pub fn folders(&self) -> Arc<Vec<FolderApp>> {
        let mut g = self.cache.lock().expect("apps cache lock");
        if let Some((t, v)) = g.as_ref() {
            if t.elapsed() < SCAN_TTL {
                return Arc::clone(v);
            }
        }
        let v = Arc::new(scan(&self.apps_dir, &self.roots));
        *g = Some((Instant::now(), Arc::clone(&v)));
        v
    }

    /// The token of an app's page: its calls to `/apps/<name>/api/` carry it. New at each start of the server.
    pub fn token(&self, f: &FolderApp) -> String {
        // the folder and its kind (system or which project) are part of the key: a page of one folder never holds another's token,
        // even when the other has the same name (a broken system app frees its name for a project app)
        let dir = f.dir.to_string_lossy();
        // fallback: a system app has no project: its kind is the empty string in the token key
        let kind = f.project.as_deref().unwrap_or("");
        crate::web::assets::sha1_hex(&[&self.secret, f.name.as_bytes(), b"\0", dir.as_bytes(), b"\0", kind.as_bytes()])[..32].to_string()
    }

    /// Forget the last scan, so the next read finds a folder made or removed a moment ago.
    pub fn rescan(&self) {
        *self.cache.lock().expect("apps cache lock") = None;
    }

    /// The folder app of this name, if its folder exists now (a fresh scan, so a folder just made is found).
    pub fn find(&self, name: &str) -> Option<FolderApp> {
        self.rescan();
        let all = self.folders();
        // a folder with a broken app.toml does not shadow a working app of the same name
        // fallback: a name held only by broken folders finds the first of them, whose error the page then shows
        all.iter().find(|f| f.name == name && f.manifest.is_ok()).or_else(|| all.iter().find(|f| f.name == name)).cloned()
    }

    /// Note that app `name` is open now; the first mark after a quiet spell wakes the loop so a `while-open` command starts at once.
    pub fn mark(&self, name: &str, now: f64) {
        let before = self.marks.lock().expect("marks lock").insert(name.to_string(), now);
        if before.is_none_or(|t| now - t > run::OPEN_S / 2.0) {
            self.run.wake();
        }
    }

    fn open(&self, name: &str, now: f64) -> bool {
        self.marks.lock().expect("marks lock").get(name).is_some_and(|t| now - t < run::OPEN_S)
    }

    /// The commands that should exist, and which should run now.
    pub fn wants(&self, now: f64) -> Vec<run::Want> {
        self.folders()
            .iter()
            .filter_map(|f| {
                // fallback: an app with a broken app.toml has no command to start; its tile shows the error
                let m = f.manifest.as_ref().ok()?;
                let command = m.command.clone()?;
                let run = match m.run? {
                    RunMode::Always => true,
                    RunMode::WhileOpen => self.open(&f.name, now),
                };
                Some(run::Want { name: f.name.clone(), dir: f.dir.clone(), command, api: m.api, run })
            })
            .collect()
    }

    // ------------------------------------------------------------ the list

    fn link_entries(&self) -> Vec<Value> {
        // fallback: no apps_json set means no link tiles, the documented default
        let Some(path) = &self.apps_json else { return vec![] };
        let err = |m: String| vec![json!({"slug": "apps-json", "name": "apps.json", "group": "Workstation", "url": "", "folder": false, "error": m})];
        let body = match std::fs::read_to_string(path) {
            Ok(b) => b,
            Err(e) => return err(format!("cannot read {}: {e}", path.display())),
        };
        let v: Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => return err(format!("{} is not JSON: {e}", path.display())),
        };
        match v.get("apps") {
            Some(Value::Array(a)) => a.clone(),
            _ => err(format!("{} has no \"apps\" list", path.display())),
        }
    }

    /// The entries of `apps.json` that make a tile, in its order, each with its slug; then the error of an unreadable file.
    /// A link tile needs an https `url`; an entry that names `file` or `offline` is a file tile.
    fn entries(&self) -> (Vec<(String, Entry)>, Vec<Value>) {
        let (good, bad): (Vec<Value>, Vec<Value>) = self.link_entries().into_iter().partition(|e| e.get("error").is_none());
        let kept: Vec<Map<String, Value>> = good
            .iter()
            .filter_map(|e| e.as_object())
            .filter(|o| is_file_entry(o) || o.get("url").and_then(Value::as_str).is_some_and(|u| u.starts_with("https://")))
            .cloned()
            .collect();
        // fallback: an entry with no name or url gets the slug base app, as Python
        let name = |o: &Map<String, Value>| text_of(o, "name").or_else(|| text_of(o, "url")).unwrap_or_else(|| "app".to_string());
        // link tiles are named first, so a file tile never changes a link's slug (its preview picture is filed under it)
        let mut order: Vec<usize> = (0..kept.len()).collect();
        order.sort_by_key(|&i| is_file_entry(&kept[i]));
        let names: Vec<String> = order.iter().map(|&i| name(&kept[i])).collect();
        let mut slug_of: HashMap<usize, String> = order.into_iter().zip(slugs(&names)).collect();
        let entries = kept
            .into_iter()
            .enumerate()
            .map(|(i, o)| {
                let slug = slug_of.remove(&i).expect("each entry was given a slug");
                let entry = if is_file_entry(&o) { Entry::File(FileApp::parse(&o), o) } else { Entry::Link(o) };
                (slug, entry)
            })
            .collect();
        (entries, bad)
    }

    /// The file tile of this slug: none when no file tile has it, the error when its entry or file is refused.
    pub fn file_app(&self, slug: &str) -> Option<Result<FileApp, Refused>> {
        self.entries().0.into_iter().find_map(|(s, e)| match e {
            Entry::File(f, _) if s == slug => Some(f),
            _ => None,
        })
    }

    /// `GET /api/apps`: the link and file tiles of `apps.json` (Python `apps_list`), then the folder apps.
    pub fn list(&self, now: f64) -> Vec<Value> {
        let mut tiles: Vec<Value> = vec![];
        let (entries, bad) = self.entries();
        for (slug, entry) in entries {
            tiles.push(match entry {
                Entry::Link(a) => self.link_tile(slug, a),
                Entry::File(f, raw) => file_tile(&slug, f, &raw),
            });
        }
        tiles.extend(bad);
        for f in self.folders().iter() {
            tiles.push(self.folder_tile(f, now));
        }
        // the page finds a tile by its slug: an error tile never takes the slug of a working app
        let taken: HashSet<String> = tiles.iter().filter(|t| t.get("error").is_none() || t.get("file").is_some()).filter_map(|t| t["slug"].as_str().map(str::to_string)).collect();
        let mut used: HashSet<String> = taken.clone();
        // a refused file tile keeps its slug: its address and the phone's stored copy go by it
        for t in tiles.iter_mut().filter(|t| t.get("error").is_some() && t.get("file").is_none()) {
            let base = t["slug"].as_str().expect("tiles have a slug").to_string();
            if taken.contains(&base) || used.contains(&base) {
                let (mut s, mut k) = (format!("{base}-error"), 2);
                while used.contains(&s) {
                    s = format!("{base}-error-{k}");
                    k += 1;
                }
                t["slug"] = json!(s);
            }
            used.insert(t["slug"].as_str().expect("tiles have a slug").to_string());
        }
        tiles
    }

    fn link_tile(&self, slug: String, mut a: Map<String, Value>) -> Value {
        let url = a["url"].as_str().expect("kept entries have a url").to_string();
        let own = a.get("own") == Some(&Value::Bool(true)) || self.github_owner.as_ref().is_some_and(|o| embed::split_https(&url).is_some_and(|(h, _, _)| h == format!("{}.github.io", o.to_lowercase())));
        a.insert("slug".into(), json!(slug));
        a.insert("own".into(), json!(own));
        let (emb, why): (Value, &str) = if self.embed.never_framed(&url) {
            (json!(false), embed::NEVER_FRAMED)
        } else if a.get("embed") == Some(&Value::Bool(false)) {
            (json!(false), embed::NO_EMBED)
        } else {
            match self.embed.verdict(&url) {
                Some((e, w)) => (json!(e), w),
                None => (Value::Null, "not checked yet"),
            }
        };
        a.insert("embed".into(), emb);
        a.insert("embed_why".into(), json!(why));
        let none = a.get("preview").and_then(Value::as_str) == Some("none");
        let img = if none { None } else { self.preview_version(&slug).map(|v| format!("/api/app-preview/{slug}?v={v}")) };
        a.insert("img".into(), json!(img));
        Value::Object(a)
    }

    fn preview_version(&self, slug: &str) -> Option<u64> {
        // fallback: a tile with no readable preview file shows no picture
        let t = std::fs::metadata(self.previews_dir.join(format!("{slug}.jpg"))).ok()?.modified().ok()?;
        // fallback: a time before the epoch is no preview version
        Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
    }

    fn folder_tile(&self, f: &FolderApp, _now: f64) -> Value {
        // fallback: a tile with no group goes under its project or Workstation
        let group = |m: Option<&Manifest>| m.and_then(|m| m.group.clone()).or_else(|| f.project.clone()).unwrap_or_else(|| "Workstation".to_string());
        match &f.manifest {
            Err(e) => json!({"slug": f.name, "name": f.name, "group": group(None), "url": "", "folder": true, "project": f.project, "error": e}),
            Ok(m) => {
                let mut t = Map::new();
                t.insert("slug".into(), json!(f.name));
                // fallback: an app with no name shows its folder name
                t.insert("name".into(), json!(m.name.clone().unwrap_or_else(|| f.name.clone())));
                t.insert("group".into(), json!(group(Some(m))));
                if let Some(n) = &m.note {
                    t.insert("note".into(), json!(n));
                }
                // fallback: an app with no icon shows the app icon
                t.insert("icon".into(), json!(m.icon.clone().unwrap_or_else(|| "app".to_string())));
                t.insert("folder".into(), json!(true));
                t.insert("project".into(), json!(f.project));
                t.insert("own".into(), json!(true));
                t.insert("img".into(), Value::Null);
                match (&m.page, &m.url) {
                    (Some(_), _) => {
                        t.insert("url".into(), json!(format!("/apps/{}/", f.name)));
                        t.insert("embed".into(), json!(true));
                    }
                    (None, Some(u)) => {
                        t.insert("url".into(), json!(u));
                        // fallback: a link not checked yet opens in the browser until its first check
                        let (e, why): (Value, &str) = if self.embed.never_framed(u) { (json!(false), embed::NEVER_FRAMED) } else { self.embed.verdict(u).map_or((Value::Null, "not checked yet"), |(e, w)| (json!(e), w)) };
                        t.insert("embed".into(), e);
                        t.insert("embed_why".into(), json!(why));
                        t.insert("folder".into(), json!(false)); // a link tile: opened like any other site
                    }
                    (None, None) => {
                        t.insert("url".into(), json!(""));
                        t.insert("tile".into(), json!(false));
                    }
                }
                let crash = m.run.and_then(|_| self.run.error(&f.name));
                if m.is_addon() {
                    let mut r = Map::new();
                    r.insert("parts".into(), json!(m.parts()));
                    if let Some(mode) = m.run {
                        r.insert("run".into(), json!(if mode == RunMode::Always { "always" } else { "while-open" }));
                        if let Some(e) = &crash {
                            r.insert("error".into(), json!(e));
                        }
                    }
                    t.insert("addon".into(), Value::Object(r));
                }
                // an app that shows nothing else is never hidden when its command failed: the tile says why
                if t.get("tile") == Some(&json!(false)) {
                    let why = crash;
                    if let Some(w) = why {
                        t.remove("tile");
                        t.insert("error".into(), json!(w));
                    }
                }
                Value::Object(t)
            }
        }
    }

    /// `GET /api/addons`: the inject script and the service worker of each valid, allowed app that has either. The page loads each
    /// script, and removes a worker under `/apps/` that no entry names (an app that was removed or lost its consent).
    pub fn addons(&self) -> Vec<Value> {
        self.folders()
            .iter()
            .filter_map(|f| {
                // fallback: an app with a broken app.toml has no script to load; its tile shows the error
                let m = f.manifest.as_ref().ok()?;
                if m.inject.is_none() && m.service_worker.is_none() {
                    return None;
                }
                // fallback: a file that vanished since the app.toml check is left out until the next scan names the error
                let version = |rel: &str| -> Option<u64> { std::fs::metadata(manifest::file_in(&f.dir, rel).ok()?).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs()) };
                let inject = match &m.inject {
                    Some(rel) => Some(format!("/apps/{}/{}?v={}", f.name, serve::encode_path(rel), version(rel)?)),
                    None => None,
                };
                let worker = m.service_worker.as_ref().map(|_| format!("/apps/{}/", f.name));
                Some(json!({"name": f.name, "inject": inject, "worker": worker}))
            })
            .collect()
    }

    /// The add-ons that stop the VPN sign-in view, read from the folders and files as they are now.
    pub fn unfit_for_view(&self) -> Vec<shipped::Unfit> {
        self.rescan();
        // fallback: an app with a broken app.toml has no code served (`serve::app_of` refuses it)
        self.folders().iter().filter_map(|f| shipped::unfit(f, f.manifest.as_ref().ok()?)).collect()
    }

    /// Whether a device can be told now that a sign-in view opened: the push add-on as shipped, answering, and a subscription that
    /// is not snoozed. The error says which of these is not so. `state_dir` holds the add-on's subscriptions.
    pub fn can_alert(&self, state_dir: &Path, now: f64) -> Result<(), String> {
        let Some(app) = self.find("push").filter(|f| f.project.is_none()) else { return Err("the push add-on is not installed".into()) };
        if let Some(why) = shipped::differs(&app) {
            return Err(format!("the push add-on is not the shipped one: {why}"));
        }
        // fallback: no port to connect to is an add-on that is not running, which refuses the view
        let listening = self.run.endpoint("push").is_some_and(|(port, _)| std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), std::time::Duration::from_secs(2)).is_ok());
        if !self.run.is_running("push") || !listening {
            return Err("the push add-on is not running".into());
        }
        let store = crate::push::store::Store::open(&state_dir.join("apps-data").join("push")).map_err(|e| format!("the push add-on's subscriptions cannot be read: {e}"))?;
        if store.count() == 0 {
            return Err("no device is subscribed to alerts".into());
        }
        if store.targets("job", now).is_empty() {
            return Err("every subscribed device has its alerts snoozed or job alerts off".into());
        }
        Ok(())
    }

    /// The preview picture of a link tile (a known slug only).
    pub fn preview_file(&self, slug: &str) -> Option<PathBuf> {
        let known = self.entries().0.iter().any(|(s, e)| s == slug && matches!(e, Entry::Link(_)));
        let f = self.previews_dir.join(format!("{slug}.jpg"));
        (known && manifest::name_ok(slug) && f.is_file()).then_some(f)
    }

    // ------------------------------------------------------------ the background loops

    fn link_urls(&self) -> Vec<String> {
        let mut v: Vec<String> = self.list(when::now()).iter().filter(|t| t.get("embed_why").and_then(Value::as_str).is_some_and(|w| w != embed::NO_EMBED && w != embed::NEVER_FRAMED)).filter_map(|t| t["url"].as_str().map(str::to_string)).collect();
        v.dedup();
        v
    }

    /// Run the preview command once over `apps.json` (low priority, bounded time); one failing site leaves the others alone.
    pub fn refresh_previews(&self) -> Result<(), String> {
        let (Some(cmd), Some(json)) = (&self.previews_cmd, &self.apps_json) else { return Ok(()) };
        let words: Vec<&str> = cmd.split_whitespace().collect();
        let Some((exe, lead)) = words.split_first() else { return Err("app_previews_cmd is empty".into()) };
        let mut c = std::process::Command::new("nice");
        c.args(["-n", "19"]).arg(crate::core::testrun::program(exe)?).args(lead).arg("--apps").arg(json).arg("--dir").arg(&self.previews_dir);
        let o = crate::run::proc::run(&mut c, Some(Duration::from_secs(PREVIEW_TIMEOUT_S))).map_err(|e| e.to_string())?;
        let bad: Vec<&str> = o.stdout.lines().filter(|l| l.starts_with("FAIL") || l.starts_with("WARN")).collect();
        if !o.succeeded() {
            return Err(format!("exit {:?}: {}", o.code, o.stderr.trim()));
        }
        if !bad.is_empty() {
            eprintln!("job serve: app previews: {}", bad.join("; "));
        }
        Ok(())
    }
}

fn text_of(o: &Map<String, Value>, k: &str) -> Option<String> {
    o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The three background loops: the add-on commands, the framing checks and the preview pictures. A server in shadow mode (read
/// only) starts none.
pub fn start_loops(app: &Arc<super::App>, addr: std::net::SocketAddr) -> Result<(), String> {
    app.apps.run.set_env(core_env(addr));
    let a = Arc::clone(app);
    std::thread::Builder::new().name("apps".into()).spawn(move || loop {
        let now = when::now();
        a.apps.run.tick(&a.apps.wants(now), now);
        a.apps.run.wait(3.0);
    }).map_err(|e| format!("cannot start the apps thread: {e}"))?;
    let a = Arc::clone(app);
    std::thread::Builder::new().name("app-embed".into()).spawn(move || loop {
        a.apps.embed.refresh(&a.apps.link_urls(), when::now());
        std::thread::sleep(Duration::from_secs(300));
    }).map_err(|e| format!("cannot start the apps framing thread: {e}"))?;
    let a = Arc::clone(app);
    if a.apps.previews_cmd.is_none() {
        eprintln!("job serve: app previews: config key app_previews_cmd is not set, so link tiles show icons and no pictures");
        return Ok(());
    }
    std::thread::Builder::new().name("app-previews".into()).spawn(move || loop {
        let now = when::now();
        let age = now - *a.apps.previews_at.lock().expect("previews lock");
        let missing = a.apps.list(now).iter().any(|t| t.get("folder") != Some(&Value::Bool(true)) && t.get("error").is_none() && t["img"].is_null() && t.get("preview").and_then(Value::as_str) != Some("none"));
        if age >= PREVIEW_EVERY_S || (age >= PREVIEW_RETRY_S && missing) {
            *a.apps.previews_at.lock().expect("previews lock") = now;
            if let Err(e) = a.apps.refresh_previews() {
                eprintln!("job serve: app previews: {e}");
            }
        }
        std::thread::sleep(Duration::from_secs(300));
    }).map_err(|e| format!("cannot start the app previews thread: {e}"))?;
    Ok(())
}
