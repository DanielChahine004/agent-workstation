//! Project docs (stage 5 part D; design sections 1, 2, 4): the correspondence viewer (`plan_docs`, the photo and file routes, the
//! Done and Seen taps), the Waiting items, the chat, the project page, and the spec checklists. One `Docs` value lives in the `App`;
//! `serve` loads it and starts the checklist worker; the sampler hands each sample to `step` (the chat); the status route and the
//! doc routes ask it.
//!
//! The nudge parking reads `Docs::headings` (job.py `who_headings`) and `Docs::waiting_by_session` (`park_waits` of `waiting_items`)
//! through `nudge::WebDocs`, registered in `App::new`.

macro_rules! rx {
    ($p:expr) => {{
        static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        R.get_or_init(|| regex::Regex::new($p).expect("fixed pattern"))
    }};
}

macro_rules! rx_bytes {
    ($p:expr) => {{
        static R: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
        R.get_or_init(|| regex::bytes::Regex::new($p).expect("fixed pattern"))
    }};
}

pub mod chat;
pub mod files;
pub mod overview;
pub mod page;
pub mod routes;
pub mod specs;
pub mod text;
pub mod track;
pub mod tree;
pub mod util;
pub mod view;

use crate::cli::ctx::Ctx;
use crate::core::state::is_shadow;
use crate::core::{fallback, Error};
use crate::web::waiting;
use chat::{session_name, Chat, StepIn};
use page::Heading;
use crate::run::diskwarn::Raised;
use serde_json::{json, Map, Value};
use specs::Specs;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use text::{doc_lines, doc_sections, is_now_line, session_marker};
use track::{DocTrack, Visual, WaitingDone};
use util::plain_md;
use view::{Homes, Roots, ViewEnv, ViewState};

/// The chat is stepped at most this often, whoever is watching (Python: every 5 s).
const STEP_EVERY_S: f64 = 5.0;

struct Loaded {
    track: DocTrack,
    done: WaitingDone,
    chat: Chat,
    specs: Specs,
    news: Mutex<waiting::News>,
    view: Mutex<ViewState>,
    homes: Mutex<Homes>,
    last_step: Mutex<f64>,
}

pub struct Docs {
    pub roots: Roots,
    state: PathBuf,
    /// For the loops, which the project rows show.
    cfg: crate::core::config::Config,
    /// The folder of the shared `correspondence_check.py` (the report-only picture check); none means the check is off.
    check_dir: Option<String>,
    loaded: OnceLock<Loaded>,
}

const CHECK_PY: &str = r#"
import importlib.util, json, sys
spec = importlib.util.spec_from_file_location("correspondence_check_vis", sys.argv[1] + "/correspondence_check.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
names = set()
out = []
for key, text in json.load(sys.stdin):
    probs = mod.visual_problems(text, names)
    out.append([key, len(probs), probs[:3]])
print(json.dumps(out))
"#;

impl Docs {
    pub fn new(ctx: &Ctx) -> Docs {
        Docs { roots: Roots::new(&ctx.cfg), state: ctx.state.dir().to_path_buf(), cfg: ctx.cfg.clone(), check_dir: ctx.cfg.correspondence_check_cmd.clone(), loaded: OnceLock::new() }
    }

    /// Read the tracking, chat and checklist files. A damaged file is an error that stops the start. Call once, before serving.
    pub fn load(&self) -> Result<(), Error> {
        let now = crate::core::when::now();
        let l = Loaded {
            track: DocTrack::load(&self.state)?,
            done: WaitingDone::new(&self.state),
            chat: Chat::load(&self.state, now)?,
            specs: Specs::new(self.roots.code().to_vec(), &self.state),
            news: Mutex::new(waiting::News::load(&self.state)?),
            view: Mutex::new(ViewState::default()),
            homes: Mutex::new(Homes::default()),
            last_step: Mutex::new(0.0),
        };
        self.loaded.set(l).map_err(|_| Error::Other("the docs were loaded twice".into()))
    }

    /// The checklist worker: runs until the process ends (the caller gives it a thread). In shadow mode it only scans: a check starts
    /// a command.
    pub fn run_specs(&self) {
        self.l().specs.run_forever(is_shadow());
    }

    /// Whether `load` has run.
    pub fn is_loaded(&self) -> bool {
        self.loaded.get().is_some()
    }

    fn l(&self) -> &Loaded {
        self.loaded.get().expect("serve loads the docs before it answers")
    }

    pub fn specs(&self) -> &Specs {
        &self.l().specs
    }

    pub fn chat(&self) -> &Chat {
        &self.l().chat
    }

    pub fn track(&self) -> &DocTrack {
        &self.l().track
    }

    pub fn done(&self) -> &WaitingDone {
        &self.l().done
    }

    /// `{section key: (problem count, first three problems)}` for each agent heading (a `## ` section with a session line), by the shared
    /// picture check. Report only. With no check configured, nothing; a configured check that cannot run is named and counted.
    fn visual(&self, text: &str) -> Visual {
        let Some(dir) = &self.check_dir else { return Visual::new() };
        if is_shadow() {
            return Visual::new(); // the check runs a Python module with write access: a preview does not run it (rows say "preview: not run")
        }
        let l = doc_lines(text);
        let secs = doc_sections(&l);
        let mut jobs: Vec<(String, String)> = vec![];
        for (n, s) in secs.iter().enumerate() {
            if s.level != 2 || !l[s.line + 1..s.end].iter().any(|x| session_marker(x).is_some()) {
                continue;
            }
            // fallback: the last section of a file runs to its end
            let end = secs[n + 1..].iter().find(|t| t.level <= 2).map_or(l.len(), |t| t.line);
            jobs.push((s.key.clone(), l[s.line..end].join("\n")));
        }
        if jobs.is_empty() {
            return Visual::new();
        }
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-I", "-B", "-c", CHECK_PY, dir]).env("PYTHONDONTWRITEBYTECODE", "1"); // -B: -I ignores the variable, and a .pyc would be written into the hooks folder
        let input = serde_json::to_vec(&jobs).expect("JSON serialises");
        let fail = |why: String| {
            fallback::used("picture check", why, "no picture-check problems on the page");
            Visual::new()
        };
        match util::run_with_input(cmd, Duration::from_secs(30), false, Some(&input)) {
            Ok(Some(r)) if r.code == Some(0) => match serde_json::from_slice::<Vec<(String, usize, Vec<String>)>>(&r.stdout) {
                Ok(v) => v.into_iter().map(|(k, n, p)| (k, (n, p))).collect(),
                Err(e) => fail(format!("its answer is not the expected JSON: {e}")),
            },
            Ok(Some(r)) => fail(format!("exit {:?}: {}", r.code, String::from_utf8_lossy(&r.stderr).lines().last().unwrap_or(""))), // fallback: no error text means an empty reason
            Ok(None) => fail("took over 30 s".into()),
            Err(e) => fail(format!("cannot run python3: {e}")),
        }
    }

    /// The rows of the status key `plan_docs` and their version.
    pub fn snapshot(&self) -> Result<(String, Vec<Value>), Error> {
        let l = self.l();
        let mut st = l.view.lock().expect("view lock");
        let env = ViewEnv { cfg: &self.cfg, roots: &self.roots, track: &l.track, done: &l.done, visual: &|t| self.visual(t), visual_off: (is_shadow() && self.check_dir.is_some()).then_some("preview: not run"), now: crate::core::when::now() };
        view::snapshot(&mut st, &env)
    }

    /// The configuration the loops are read with.
    pub fn config(&self) -> &crate::core::config::Config {
        &self.cfg
    }

    /// Everything that waits on the user in the correspondence files (the rows), oldest first, each with the `open_url` of the live
    /// agent that owns its session (the status block `waiting`). Items the user ticked off with Done are already left out of the rows.
    pub fn waiting_items(rows: &[Value], agents: &[Value], replaced: Option<&Value>) -> Vec<Value> {
        let url: HashMap<&str, &Value> = agents.iter().filter_map(|a| Some((a.get("id")?.as_str()?, a.get("open_url")?))).collect();
        let mut out: Vec<Map<String, Value>> = vec![];
        for r in rows {
            let Some(ws) = r.get("waiting").and_then(Value::as_array) else { continue };
            for w in ws {
                let mut w = w.as_object().expect("a waiting item is an object").clone();
                let sid = w.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
                // fallback: an item whose session has no live agent has no open link
                let open = sid.as_deref().and_then(|s| url.get(s)).map_or(Value::Null, |v| (*v).clone());
                // fallback: an item whose session has no title keeps its agent text
                let agent = session_name(sid.as_deref(), agents, replaced).map(Value::from).unwrap_or_else(|| w.get("agent").cloned().unwrap_or(Value::Null));
                w.insert("open_url".into(), open);
                w.insert("agent".into(), agent);
                out.push(w);
            }
        }
        out.sort_by(|a, b| a["t"].as_f64().expect("t is a number").total_cmp(&b["t"].as_f64().expect("t is a number")).then(a["id"].as_str().cmp(&b["id"].as_str())));
        out.into_iter().map(Value::Object).collect()
    }

    /// A standing low-disk warning (`run::diskwarn`) as a Waiting item. No session or project owns it, and `fixed`: the page gives
    /// it no button, its id is not of the form `POST /api/waiting/<id>/done` takes, and it leaves when the warning does.
    fn disk_item(w: &Raised) -> Value {
        json!({"id": format!("disk:{}", w.disk), "kind": "disk", "fixed": true, "project": "", "project_label": "Disk space low",
            "session": null, "agent": null, "open_url": null, "text": w.notice, "t": w.warned_at})
    }

    /// The VPN down while cluster jobs (`--on`) are queued or running: one Waiting item, `fixed` as the disk one, gone as soon as
    /// the VPN is up or no such job remains. An unknown state is no item.
    fn vpn_item(v: &Map<String, Value>) -> Option<Value> {
        let vpn = v.get("vpn").filter(|x| x["state"] == "down")?;
        let n = v.get("jobs").and_then(Value::as_array)?.iter().filter(|j| {
            j["on"].as_str().is_some_and(|o| !o.is_empty()) && j["state"].as_str().and_then(crate::core::record::lane_of).is_some()
        }).count();
        let jobs = match n {
            0 => return None,
            1 => "1 cluster job waits".to_string(),
            n => format!("{n} cluster jobs wait"),
        };
        // with a Reconnect button the item carries it; without one the user goes to the PC
        let how = if crate::web::vpn::has_button(vpn) { "" } else { " Reconnect it on the PC." };
        Some(json!({"id": "vpn:down", "kind": "vpn", "fixed": true, "project": "", "project_label": "Cluster VPN", "session": null, "agent": null,
            "open_url": null, "url": vpn.get("signin_url"), "text": format!("The cluster VPN is down: {jobs}.{how}"), "t": vpn["since"]}))
    }

    /// `{session id: sorted ids of its Waiting items}` (job.py `park_waits`).
    pub fn waiting_by_session(items: &[Value]) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for w in items {
            if let (Some(s), Some(i)) = (w.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()), w.get("id").and_then(Value::as_str)) {
                out.entry(s.to_string()).or_default().push(i.to_string());
            }
        }
        out.values_mut().for_each(|v| v.sort());
        out
    }

    /// Every heading of every project's correspondence.md (job.py `who_headings`): `t` is when the section last changed as the
    /// tracking has it, else the file's modification time. A plan that cannot be read has no headings here (its row says why).
    pub fn headings(&self) -> Result<Vec<Heading>, Error> {
        let mut out = vec![];
        for name in self.roots.names().0 {
            // a project folder that cannot be looked at has no headings; its row in the status says why (named and counted here)
            let d = match self.roots.doc_dir(&name) {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => {
                    fallback::used_once(&name, "who headings", e, "no headings from that project");
                    continue;
                }
            };
            // fallback: a plan that cannot be read has no headings; its row says why
            let Ok((_, text, md)) = files::doc_read(&d) else { continue };
            use std::os::unix::fs::MetadataExt;
            let mt = md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9;
            out.extend(self.headings_of(&name, &d, &text, mt));
        }
        Ok(out)
    }

    fn headings_of(&self, name: &str, d: &std::path::Path, text: &str, mt: f64) -> Vec<Heading> {
        let l = doc_lines(text);
        doc_sections(&l)
            .iter()
            .map(|s| {
                let sid = l.get(s.line + 1).and_then(|x| session_marker(x));
                let now = l[s.line + 1..s.end].iter().find(|x| is_now_line(x)).map(|x| plain_md(&x.trim()[4..])).filter(|n| !n.is_empty());
                // fallback: a section with no record is dated by the file time
                Heading { title: plain_md(&s.title), sid, now, t: self.l().track.section_time(name, &s.key).unwrap_or(mt), file: d.join("correspondence.md").display().to_string(), mtime: mt }
            })
            .collect()
    }

    /// `{session id: [project key]}`: the projects whose correspondence.md has a heading owned by that session.
    pub fn session_homes(&self) -> Result<HashMap<String, Vec<String>>, Error> {
        self.l().homes.lock().expect("homes lock").get(&self.roots, Duration::from_secs(15))
    }

    /// The thread of a job run by session `sid` (job.py `chat_job_project`): the project the cwd lies in, except for a job run outside
    /// every project folder (a scratch clone): then the project whose correspondence.md has a heading of that session.
    fn job_project(&self, ctx: &Ctx, j: &Value, sid: &str) -> Result<String, Error> {
        let cwd_raw = j.get("cwd").and_then(Value::as_str);
        let stored = j.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
        let p = crate::cli::status::project_now(ctx, cwd_raw, stored);
        let cwd = cwd_raw.unwrap_or("").replace('\\', "/").trim_end_matches('/').to_string(); // fallback: a job with no cwd lies in no folder
        let bases: Vec<&std::path::Path> = self.roots.code().iter().map(|p| p.as_path()).chain(self.roots.win()).chain(std::iter::once(self.roots.opt())).collect();
        let inside = bases.iter().any(|b| cwd.starts_with(&format!("{}/", b.display())));
        let last = cwd.rsplit('/').next().expect("a split has a first piece");
        if inside || stored.is_some_and(|s| s != last) {
            return Ok(p);
        }
        // fallback: a session with no home project keeps the job project
        Ok(self.session_homes()?.get(sid).and_then(|h| h.first()).map_or(p, |h| h.split_once('/').map_or(h.clone(), |(_, r)| r.to_string())))
    }

    /// Give the chat one sample: what the correspondence files and the finished jobs say changed. Rate limited; a failure is logged.
    pub fn step(&self, ctx: &Ctx, v: &Map<String, Value>) {
        let now = crate::core::when::now();
        {
            let mut last = self.l().last_step.lock().expect("step lock");
            if now - *last < STEP_EVERY_S {
                return;
            }
            *last = now;
        }
        let run = || -> Result<(), Error> {
            let l = self.l();
            let (_, rows) = self.snapshot()?;
            let empty = vec![];
            let agents = v.get("agents").and_then(Value::as_array).unwrap_or(&empty); // fallback: a sample with no agents list (stage 4 part B puts it there) has none
            let jobs = v.get("jobs").and_then(Value::as_array).unwrap_or(&empty); // fallback: a sample with no jobs list has none
            let first_err: Mutex<Option<Error>> = Mutex::new(None);
            let jp = |j: &Value, sid: &str| match self.job_project(ctx, j, sid) {
                Ok(p) => p,
                Err(e) => {
                    *first_err.lock().expect("error lock") = Some(e);
                    String::new()
                }
            };
            if let Some(vpn) = v.get("vpn") {
                l.chat.vpn_notices(vpn, now)?;
            }
            l.chat.step(&StepIn { rows: &rows, agents, jobs, now, replaced: v.get("replaced"), track: &l.track, job_project: &jp })?;
            if !is_shadow() {
                // the low-disk warnings, the VPN and the open questions are announced by their own alerts
                let disks = crate::run::diskwarn::raised_in(v.get("machine").and_then(|m| m.get("disks")))?;
                let list = self.waiting_list(ctx, v, &rows, &disks, &[])?;
                let mut news = l.news.lock().expect("news lock");
                news.note(&list, now)?;
                l.chat.waiting_notices(&news.recent(now))?;
            }
            match first_err.into_inner().expect("error lock") {
                Some(e) => Err(e),
                None => Ok(()),
            }
        };
        if let Err(e) = run() {
            eprintln!("job serve: chat: {e}");
        }
    }

    /// The one list of what waits on the user (status `waiting`): the low-disk warnings `disks` and the VPN item first (a list cut
    /// short at the end keeps them), the correspondence files' items, `questions` (the open ones of the status), every project's
    /// tree steps and `plan/waiting.jsonl` items that are not put aside, and the command cards that wait for a tap. `v` is the
    /// status or the sample: its `agents`, `jobs`, `vpn` and `replaced` are read. `rows` are the plan rows the caller's own
    /// [`Docs::snapshot`] gave: a second one would read every project's tree again.
    pub fn waiting_list(&self, ctx: &Ctx, v: &Map<String, Value>, rows: &[Value], disks: &[Raised], questions: &[Value]) -> Result<Vec<Value>, Error> {
        let empty = vec![];
        let agents = v.get("agents").and_then(Value::as_array).unwrap_or(&empty); // fallback: a sample with no agents list has none
        let jobs = v.get("jobs").and_then(Value::as_array).unwrap_or(&empty); // fallback: a sample with no jobs list has none
        let mut out: Vec<Value> = disks.iter().map(Self::disk_item).collect();
        out.extend(Self::vpn_item(v));
        out.extend(Self::waiting_items(rows, agents, v.get("replaced")).into_iter().map(|mut w| {
            w["kind"] = json!(waiting::Kind::Item);
            w
        }));
        let mut entries: Vec<waiting::Entry> = waiting::questions(questions, agents);
        entries.extend(waiting::projects(&self.roots, crate::core::when::now(), agents, v.get("replaced"))?);
        entries.extend(waiting::commands(ctx, jobs, agents, v.get("replaced")));
        out.extend(entries.into_iter().map(|e| serde_json::to_value(e).expect("a waiting entry serialises")));
        let news = self.l().news.lock().expect("news lock");
        for w in &mut out {
            news.date(w);
        }
        drop(news);
        Ok(out)
    }

    /// The status keys of the docs part, added to the status answer: `plan_docs_ver`, `plan_docs` (unless the page holds this version,
    /// `pdv`), `wait_pill`, `wait_notices` (the new waiting items to push, when there are any), `spec_projects_ver`,
    /// `spec_projects` (unless `phave` is this version), `chat`. Returns the plan rows, for [`Docs::waiting_list`] of this build.
    pub fn add_status(&self, v: &mut Map<String, Value>, pdv: Option<&str>, phave: Option<&str>) -> Result<Vec<Value>, Error> {
        let (dver, rows) = self.snapshot()?;
        v.insert("plan_docs_ver".into(), json!(dver));
        v.insert("wait_pill".into(), json!(false)); // the push for a new Waiting item is switched off, as Python (WAITING_ALERTS)
        let notices = self.l().news.lock().expect("news lock").recent(crate::core::when::now());
        if !notices.is_empty() {
            v.insert("wait_notices".into(), json!(notices));
        }
        if pdv != Some(dver.as_str()) {
            v.insert("plan_docs".into(), json!(rows));
        }
        let (pver, block) = self.l().specs.snapshot();
        v.insert("spec_projects_ver".into(), json!(pver));
        if phave != Some(pver.as_str()) {
            v.insert("spec_projects".into(), block);
        }
        v.insert("chat".into(), self.l().chat.status());
        Ok(rows)
    }

    /// The JSON of `GET /api/project-page`, or None for a project that does not exist.
    pub fn project_page(&self, name: &str, agents: &[Value], replaced: Option<&Value>) -> Result<Option<Value>, Error> {
        let Some(d) = self.roots.doc_dir(name)? else { return Ok(None) };
        let (_, rows) = self.snapshot()?;
        let row = rows.iter().find(|r| r["name"] == name);
        let file = d.join("correspondence.md").display().to_string();
        let heads: Vec<Heading> = match files::doc_read(&d) {
            Ok((_, text, md)) => {
                use std::os::unix::fs::MetadataExt;
                self.headings_of(name, &d, &text, md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9)
            }
            // a plan that cannot be read has no headings; the page still shows the rest
            // fallback: a plan that cannot be read has no headings; the page still shows the rest
            Err(_) => vec![],
        };
        debug_assert!(heads.iter().all(|h| h.file == file));
        page::page_view(name, &d, row, &heads, agents, replaced).map(Some)
    }
}
