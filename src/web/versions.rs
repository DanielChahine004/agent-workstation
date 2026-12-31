//! The Versions page's routes and the automatic update.
//!
//! `GET /api/versions` (the lineage, the version in use, the mode, when GitHub was last reached), `POST /api/versions/use`,
//! `POST /api/versions/mode`, `POST /api/versions/fork`. Each POST has passed the Host and CSRF checks of routes.rs.
//!
//! Rule for a build from source (no release marker): the update mode cannot be set, because "auto" would replace the build the user
//! compiled; everything else works, including `use` (a downloaded release replaces the source build and `previous` returns to it).
//! `use` is refused when no dashboard service was installed by `job install` (there is nothing to restart on the new version).

use super::http::{Out, Req};
use super::App;
use crate::cli::versions::{self as cv, RepoList};
use crate::core::config::{Config, UpdateMode};
use crate::core::state::{self, Mode};
use crate::core::versions::{self as v, Release, Running, Semver};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// The most any of the POST routes takes.
pub const BODY_MAX: usize = 1024;
/// Nobody has looked at the page for this long: the dashboard may restart itself on a new version.
pub const IDLE_S: f64 = 600.0;
/// An automatic check is made this often.
pub const CHECK_S: f64 = 86400.0;

fn auto_path(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("versions_auto.json")
}

fn read_auto(state_dir: &Path) -> Result<Value, String> {
    let p = auto_path(state_dir);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is not JSON: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

fn write_auto(state_dir: &Path, v: &Value) -> Result<(), String> {
    state::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    state::write_atomic(&auto_path(state_dir), v.to_string().as_bytes(), Mode::Default).map_err(|e| e.to_string())
}

fn source_reason(run: &Running) -> Option<String> {
    run.is_source().then(|| format!("built from source, commit {}", run.commit.as_deref().unwrap_or("unknown")))  // fallback: a build with no commit shows unknown in the reason
}

/// Why the mode cannot be changed, if it cannot.
fn mode_locked(run: &Running) -> Option<String> {
    source_reason(run).or_else(|| cv::env_override("JOB_UPDATE").err())
}

fn usable(rel: &Release) -> Result<(), String> {
    let name = v::this_asset().map_err(|e| e.to_string())?;
    if rel.asset(&name).is_none() || rel.asset(&format!("{name}.sha256")).is_none() {
        return Err(format!("no build for this machine ({name})"));
    }
    Ok(())
}

/// The page's data.
pub fn view(cfg: &Config, home: &Path, now: f64) -> Result<Value, String> {
    let run = cv::running(cfg, home)?;
    let line = cv::line_in_use(cfg, &run);
    let lists: Vec<RepoList> = cv::list_repos(&cfg.state_dir, &cv::repos_of(cfg, &run), now, false)?;
    let current = run.tag.as_deref().and_then(Semver::parse);
    let on_line: Vec<Release> = lists.iter().filter(|l| l.repo == line).flat_map(|l| l.releases.clone()).collect();
    let asset = v::this_asset().map_err(|e| e.to_string())?;
    let newest = v::newest(&on_line, &asset).filter(|n| match (&current, Semver::parse(&n.tag)) {
        (Some(c), Some(n)) => &n > c,
        _ => false,
    });
    let rows: Vec<Value> = cv::rows_of(&cfg.update_repo, &lists)
        .iter()
        .map(|r| {
            let rel = &r.release;
            let status = if rel.repo != line {
                "other"
            } else if run.tag.as_deref() == Some(rel.tag.as_str()) {
                "current"
            } else {
                match (&current, Semver::parse(&rel.tag)) {
                    (Some(c), Some(t)) if &t > c => "newer",
                    (Some(_), Some(_)) => "older",
                    _ => "other",
                }
            };
            json!({"repo": rel.repo, "tag": rel.tag, "date": rel.date, "line": rel.line, "fork": r.fork, "base": r.base, "status": status,
                   "usable": usable(rel).is_ok(), "why_not": usable(rel).err()})  // fallback: a release with no build for this machine shows the reason in why_not
        })
        .collect();
    let bad = lists.iter().find(|l| l.error.is_some());
    let auto = read_auto(&cfg.state_dir)?;
    let switched = auto["switched"].as_object().filter(|s| s.get("tag").and_then(Value::as_str) == run.tag.as_deref());
    let previous = cv::previous(&cv::versions_dir(cfg, home))?.map(|p| cv::label_of(&cv::versions_dir(cfg, home), &p).1);
    let can_switch: Result<(), String> = crate::cli::install::read_manifest().map(|_| ()).map_err(|f| crate::cli::ctx::describe(&f));
    Ok(json!({
        "current": {"tag": run.tag, "repo": run.repo, "commit": run.commit, "source": run.is_source()},
        "line": line,
        "main": cfg.update_repo,
        "forks": cfg.forks,
        "mode": cfg.update.word(),
        "mode_locked": mode_locked(&run),
        "newest": newest.map(|n| &n.tag),
        "rows": rows,
        "previous": previous,
        "can_switch": can_switch.is_ok(),  // fallback: the page asks only whether the buttons may show, the reason is sent beside
        "cannot_switch_because": can_switch.clone().err(),
        "cannot_switch_short": can_switch.err().map(|w| if w.starts_with("not installed with `job install`") { "this copy was not installed with `job install`".to_string() } else { w }),
        "checked_at": lists.iter().filter_map(|l| l.fetched_at).fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.max(t)))),  // fallback: no fetch time gives no checked time
        "offline": bad.map(|l| json!({"repo": l.repo, "kind": l.error.as_deref().map(cv::error_kind), "since": l.offline_since, "since_hm": l.offline_since.map(cv::hm), "error": l.error})),
        "auto_failed": auto["failed"].as_object().filter(|f| f.get("tag").and_then(Value::as_str) != run.tag.as_deref()).map(|f| json!({"tag": f.get("tag"), "why": f.get("why"), "at_hm": f.get("at").and_then(Value::as_f64).map(cv::hm)})),
        "auto": switched.map(|s| json!({"tag": s.get("tag"), "at": s.get("at"), "at_hm": s.get("at").and_then(Value::as_f64).map(cv::hm)})),
    }))
}

pub fn get(_app: &Arc<App>) -> Out {
    let now = crate::core::when::now();
    let r = setup(_app).map_err(|o| String::from_utf8_lossy(&o.body).into_owned()).and_then(|(cfg, home)| view(&cfg, &home, now));
    match r {
        Ok(v) => Out::json(200, &v).header("Cache-Control", "no-store"),
        Err(e) => {
            eprintln!("job serve: versions: {e}");
            Out::text(500, &format!("versions: {e}"))
        }
    }
}

fn body(req: &Req, keys: &[&str]) -> Result<Value, Out> {
    let v: Value = serde_json::from_slice(&req.body).map_err(|e| Out::text(400, &format!("bad JSON: {e}")))?;
    let o = v.as_object().ok_or_else(|| Out::text(400, "the body must be a JSON object"))?;
    if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(Out::text(400, &format!("unknown field {k:?}; this route takes {}", keys.join(", "))));
    }
    Ok(v)
}

/// The config read afresh (the mode and the forks change while the server runs), with the state folder this server uses.
fn setup(app: &App) -> Result<(Config, std::path::PathBuf), Out> {
    let mut cfg = Config::load().map_err(|e| Out::text(500, &format!("versions: {e}")))?;
    cfg.state_dir = app.ctx.cfg.state_dir.clone();
    let home = std::env::var("HOME").map_err(|_| Out::text(500, "versions: HOME is not set"))?;
    Ok((cfg, home.into()))
}

/// `POST /api/versions/use {"tag": "v0.3.0" | "latest" | "previous", "repo": "OWNER/REPO"}`: `repo` names the fork (or the main
/// repository); without it, the line in use. The answer comes when the new binary is in place; the services restart a second later.
pub fn post_use(_app: &Arc<App>, req: &Req) -> Out {
    let v = match body(req, &["tag", "repo"]) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let Some(tag) = v["tag"].as_str().filter(|t| *t == "previous" || *t == "latest" || v::valid_tag(t)) else { return Out::text(400, "\"tag\" must be a release tag, \"latest\" or \"previous\"") };
    let (cfg, home) = match setup(_app) {
        Ok(x) => x,
        Err(o) => return o,
    };
    let run = match cv::running(&cfg, &home) {
        Ok(r) => r,
        Err(e) => return Out::text(500, &e),
    };
    if let Err(f) = crate::cli::install::read_manifest() {
        return Out::text(409, &crate::cli::ctx::describe(&f));
    }
    let now = crate::core::when::now();
    let mut target: (String, Option<String>) = (tag.to_string(), None);
    let switched = if tag == "previous" {
        let vd = cv::versions_dir(&cfg, &home);
        match cv::previous(&vd) {
            Ok(Some(p)) => target = (cv::label_of(&vd, &p).1, None),
            Ok(None) => {}
            Err(e) => return Out::text(500, &e),
        }
        cv::switch_previous(&cfg, &home)
    } else {
        let repo = match v["repo"].as_str() {
            Some(r) if v::valid_repo(r) => r.to_string(),
            Some(r) => return Out::text(400, &format!("{r:?} is not a GitHub name like OWNER/REPO")),
            None => cv::line_in_use(&cfg, &run),
        };
        let mut repos = cv::repos_of(&cfg, &run);
        if !repos.contains(&repo) {
            return Out::text(404, &format!("{repo} is not a listed repository; add it as a fork first"));
        }
        repos.retain(|r| *r == repo);
        let lists = match cv::list_repos(&cfg.state_dir, &repos, now, true) {
            Ok(l) => l,
            Err(e) => return Out::text(500, &e),
        };
        match cv::pick(&lists, &repo, tag) {
            Ok(rel) => {
                target = (rel.tag.clone(), Some(repo.clone()));
                cv::switch_release(&cfg, &home, rel)
            }
            Err(e) => return Out::text(404, &e),
        }
    };
    match switched {
        Ok(s) => {
            if s.changed {
                if let Err(e) = cv::restart_later(&cfg, &home) {
                    return Out::text(500, &format!("switched to {}, but the restart did not start: {e}", s.label));
                }
                eprintln!("job serve: versions: switched to {} on request; the services restart", s.label);
            }
            let stay = if s.changed { cv::stay_when_older(&cfg, &run, &target.0, target.1.as_deref()) } else { Ok(None) };
            let note = match stay {
                Ok(Some(n)) => n,
                Ok(None) => "Running jobs are separate processes and keep running.".to_string(),
                Err(e) => format!("Running jobs keep running. The update mode could not be changed: {e}"),
            };
            Out::json(200, &json!({"tag": s.label, "repo": s.repo, "changed": s.changed, "restarting": s.changed, "note": note}))
        }
        Err(e) => {
            eprintln!("job serve: versions: use {tag}: {e}");
            Out::text(409, &e)
        }
    }
}

/// `POST /api/versions/mode {"mode": "auto" | "stay"}`.
pub fn post_mode(_app: &Arc<App>, req: &Req) -> Out {
    let v = match body(req, &["mode"]) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let mode = match v["mode"].as_str() {
        Some("auto") => UpdateMode::Auto,
        Some("stay") => UpdateMode::Stay,
        _ => return Out::text(400, "\"mode\" must be \"auto\" or \"stay\""),
    };
    let (cfg, home) = match setup(_app) {
        Ok(x) => x,
        Err(o) => return o,
    };
    let run = match cv::running(&cfg, &home) {
        Ok(r) => r,
        Err(e) => return Out::text(500, &e),
    };
    if let Some(why) = mode_locked(&run) {
        return Out::text(409, &format!("the update mode cannot be changed: {why}"));
    }
    match cv::set_mode(mode) {
        Ok(()) => Out::json(200, &json!({"mode": mode.word()})),
        Err(e) => Out::text(409, &e),
    }
}

/// `POST /api/versions/fork {"repo": "OWNER/REPO", "add": true}` or `{"repo": ..., "rm": true}`. An added fork must answer GitHub.
pub fn post_fork(_app: &Arc<App>, req: &Req) -> Out {
    let v = match body(req, &["repo", "add", "rm"]) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let Some(repo) = v["repo"].as_str() else { return Out::text(400, "\"repo\" must be OWNER/REPO") };
    let add = match (v["add"].as_bool(), v["rm"].as_bool()) {
        (Some(true), None | Some(false)) => true,
        (None | Some(false), Some(true)) => false,
        _ => return Out::text(400, "give exactly one of \"add\": true or \"rm\": true"),
    };
    if add {
        if !v::valid_repo(repo) {
            return Out::text(400, &format!("{repo:?} is not a GitHub name like OWNER/REPO"));
        }
        let (cfg, _) = match setup(_app) {
            Ok(x) => x,
            Err(o) => return o,
        };
        if let Err(e) = cv::list_repos(&cfg.state_dir, &[repo.to_string()], crate::core::when::now(), true).and_then(|l| match &l[0].error {
            Some(e) => Err(format!("cannot read the releases of {repo}: {e}")),
            None => Ok(()),
        }) {
            return Out::text(409, &e);
        }
    }
    match cv::edit_forks(repo, add) {
        Ok(forks) => Out::json(200, &json!({"forks": forks})),
        Err(e) => Out::text(409, &e),
    }
}

// ---------------------------------------------------------------------------------------------------- automatic update

/// What one look of the automatic update decided.
#[derive(Debug, PartialEq)]
pub enum Auto {
    /// The mode is `stay`, or the build is from source: nothing changes by itself.
    Off(String),
    /// Somebody looked at the page in the last ten minutes.
    Viewed,
    /// Checked less than a day ago.
    NotDue,
    /// Checked now: already the newest of the line.
    Current(String),
    /// Switched to this tag; the services must restart.
    Switched(String),
    /// The newest release is the one that failed and was rolled back; skipped until a newer one is out.
    Failed(String),
}

/// One look: in `auto` mode, not while the page is being viewed, at most once a day, take the newest release of the line in use.
/// `run` is the version in use; `idle_for` is the seconds since anybody looked at the page. `switch` does the switch ([`cv::switch_release`]); the caller restarts.
pub fn auto_step(cfg: &Config, home: &Path, run: &Running, now: f64, idle_for: f64, switch: &dyn Fn(&Config, &Path, &Release) -> Result<cv::Switched, String>) -> Result<Auto, String> {
    if cfg.update != UpdateMode::Auto {
        return Ok(Auto::Off("update is stay".into()));
    }
    if let Some(why) = source_reason(run) {
        return Ok(Auto::Off(why));
    }
    if idle_for < IDLE_S {
        return Ok(Auto::Viewed);
    }
    let mut auto = read_auto(&cfg.state_dir)?;
    if auto["checked_at"].as_f64().is_some_and(|t| now - t < CHECK_S) {
        return Ok(Auto::NotDue);
    }
    let line = cv::line_in_use(cfg, run);
    let lists = cv::list_repos(&cfg.state_dir, std::slice::from_ref(&line), now, true)?;
    if let Some(e) = &lists[0].error {
        return Err(format!("cannot read the releases of {line}: {e}"));
    }
    auto["checked_at"] = json!(now);
    write_auto(&cfg.state_dir, &auto)?;
    let (cur_tag, cur) = (run.tag.clone().expect("a release build has a tag"), run.tag.as_deref().and_then(Semver::parse));
    let cur = cur.ok_or_else(|| format!("the running version {cur_tag:?} is not a version number, so a newer one cannot be told"))?;
    let asset = v::this_asset().map_err(|e| e.to_string())?;
    let Some(new) = v::newest(&lists[0].releases, &asset).filter(|n| Semver::parse(&n.tag).is_some_and(|t| t > cur)) else { return Ok(Auto::Current(cur_tag)) };
    if auto["failed"]["tag"].as_str() == Some(new.tag.as_str()) {
        return Ok(Auto::Failed(new.tag.clone()));
    }
    let s = switch(cfg, home, new)?;
    auto["switched"] = json!({"tag": new.tag, "repo": new.repo, "at": now, "from": cur_tag});
    write_auto(&cfg.state_dir, &auto)?;
    Ok(if s.changed { Auto::Switched(new.tag.clone()) } else { Auto::Current(new.tag.clone()) })
}

/// The timer's action: [`auto_step`] with the real switch and, after a switch, the restart.
pub fn auto_timer(app: &Arc<App>) -> Result<String, String> {
    let (cfg, home) = setup(app).map_err(|o| String::from_utf8_lossy(&o.body).into_owned())?;
    let now = crate::core::when::now();
    let run = cv::running(&cfg, &home)?;
    // a server that has just started (after a switch, say) cannot know that nobody is looking: it is idle only since its start
    let idle = app.idle_for(now).min(now - app.started);
    let r = auto_step(&cfg, &home, &run, now, idle, &cv::switch_release)?;
    if let Auto::Switched(tag) = &r {
        cv::restart_later(&cfg, &home)?;
        return Ok(format!("update: switched to {tag}; the services restart"));
    }
    Ok(format!("update: {r:?}"))
}
