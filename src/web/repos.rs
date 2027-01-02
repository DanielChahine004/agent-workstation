//! `GET /api/repos`: the owner's GitHub repositories and where each is cloned on this machine (job.py `_repos_local_scan`, `_gh_repo_list`,
//! `repos_merge`, `repos_info`), for the phone connector's `repos` tool. The scan runs on its own thread: `{"t": null}` until the first
//! one ends. The owner is the config key `github_owner`; without it, or when `gh` fails, the answer says so in `error` (Python leaves
//! `{"t": null}` and logs).

use super::upstream::exec::{capture, Failed};
use super::workspaces::{checkout_main, clean_remote, normalize_github_remote, origin_url};
use super::App;
use crate::core::when;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const TTL_S: f64 = 1800.0;
const RETRY_S: f64 = 300.0;
const GH_TIMEOUT_S: f64 = 120.0;
const SKIP: [&str; 9] = ["node_modules", ".pixi", ".venv", "venv", "build", "__pycache__", ".cache", "site-packages", "dist"];

/// (side, shown root, filesystem root, [(folder under the root, how many levels down to look)])
type Spot = (&'static str, String, PathBuf, Vec<(PathBuf, usize)>);

fn spots(app: &App) -> Vec<Spot> {
    let cfg = &app.ctx.cfg;
    let home = app.ctx.home.clone();
    let mut wsl: Vec<(PathBuf, usize)> = cfg.project_roots.iter().map(|p| (p.clone(), 3)).collect();
    wsl.push((cfg.opt_root.clone(), 2));
    wsl.push((home.clone(), 1));
    let mut out = vec![("WSL", "~".to_string(), home, wsl)];
    if let Some(w) = &cfg.win_code {
        if let Some(root) = w.parent() {
            out.push(("Windows", win_shown(root), root.to_path_buf(), vec![(w.clone(), 3)]));
        }
    }
    out
}

fn win_shown(p: &Path) -> String {
    let t = p.display().to_string();
    match t.strip_prefix("/mnt/").and_then(|r| r.split_once('/')) {
        Some((d, rest)) if d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic() => format!("{}:\\{}", d.to_uppercase(), rest.replace('/', "\\")),
        _ => t,
    }
}

/// Every git checkout under the scan roots: `{"clones": [{side, path, remote, worktrees}]}` (worktrees are counted onto their main clone).
fn local_scan(spots: &[Spot]) -> Vec<Value> {
    struct Found {
        side: &'static str,
        shown: String,
        root: PathBuf,
        p: PathBuf,
        kind: &'static str,
        main: PathBuf,
    }
    let mut found: Vec<Found> = vec![];
    for (side, shown, root, places) in spots {
        for (base, depth) in places {
            let mut stack = vec![(base.clone(), 1usize)];
            while let Some((folder, level)) = stack.pop() {
                // fallback: a folder that cannot be listed has no checkouts to find (Python skips it)
                let Ok(rd) = std::fs::read_dir(&folder) else { continue };
                let mut names: Vec<String> = rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect(); // fallback: an entry that cannot be read is left out
                names.sort();
                for n in names {
                    if SKIP.contains(&n.as_str()) || n.starts_with('.') {
                        continue;
                    }
                    let p = folder.join(&n);
                    // fallback: a folder whose git entry cannot be inspected has no checkout to find
                    if std::fs::symlink_metadata(p.join(".git")).is_ok() {
                        if let Some((kind, main)) = checkout_main(&p) {
                            found.push(Found { side, shown: shown.clone(), root: root.clone(), p, kind, main });
                        }
                    } else if level < *depth && p.is_dir() && !std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                        stack.push((p, level + 1));
                    }
                }
            }
        }
    }
    let show = |f: &Found| {
        let rel = f.p.strip_prefix(&f.root).map(|r| r.display().to_string()).unwrap_or_else(|_| f.p.display().to_string()); // fallback: a folder outside its root is shown in full
        if f.side == "Windows" { format!("{}\\{}", f.shown, rel.replace('/', "\\")) } else { format!("{}/{}", f.shown, rel) }
    };
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()); // fallback: a path that cannot be resolved stands as written
    let mut clones: Vec<(PathBuf, Value)> = vec![];
    for f in found.iter().filter(|f| f.kind == "main") {
        let remote = std::fs::read_to_string(f.p.join(".git/config")).ok().and_then(|t| origin_url(&t)); // fallback: no readable config means no known remote
        clones.push((real(&f.p), json!({"side": f.side, "path": show(f), "remote": remote, "worktrees": 0})));
    }
    for f in found.iter().filter(|f| f.kind == "worktree") {
        let m = real(&f.main);
        if let Some((_, c)) = clones.iter_mut().find(|(k, _)| *k == m) {
            // fallback: a main clone with no worktree count starts at zero
            c["worktrees"] = json!(c["worktrees"].as_u64().unwrap_or(0) + 1);
        }
    }
    let mut v: Vec<Value> = clones.into_iter().map(|(_, c)| c).collect();
    v.sort_by(|a, b| {
        // fallback: a clone with no side or path text sorts as empty text
        let k = |c: &Value| (c["side"].as_str().unwrap_or("").to_string(), c["path"].as_str().unwrap_or("").to_lowercase());
        k(a).cmp(&k(b))
    });
    v
}

/// The owner's repos from `gh repo list`; a field this `gh` does not know is dropped and the call retried.
fn gh_repo_list(owner: &str) -> Result<Vec<Value>, String> {
    let exe = match std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("gh")).find(|p| p.is_file())) {
        Some(p) => p,
        None => PathBuf::from(std::env::var_os("HOME").ok_or("cannot run gh: HOME is not set")?).join(".pixi/bin/gh"),
    };
    let mut fields = vec!["name", "description", "visibility", "pushedAt", "url", "isFork", "parent", "homepageUrl"];
    static UNKNOWN_FIELD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let unknown_field = UNKNOWN_FIELD.get_or_init(|| regex::Regex::new(r#"Unknown JSON field: "(\w+)""#).expect("fixed pattern"));
    for _ in 0..fields.len() {
        let mut c = std::process::Command::new(crate::core::testrun::program(&exe)?);
        c.args(["repo", "list", owner, "--limit", "200", "--json", &fields.join(",")]).env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1");
        let d = match capture(&mut c, GH_TIMEOUT_S) {
            Ok(d) => d,
            Err(Failed::Spawn(m)) => return Err(format!("cannot run gh: {m}")),
            Err(Failed::TimedOut) => return Err("gh repo list timed out".into()),
            Err(Failed::Io(m)) => return Err(format!("gh repo list: {m}")),
        };
        if d.code == Some(0) {
            return match serde_json::from_slice::<Value>(&d.stdout) {
                Ok(Value::Array(v)) => Ok(v),
                Ok(_) => Err("gh repo list did not answer a list".into()),
                Err(e) => Err(format!("gh repo list: the answer is not JSON: {e}")),
            };
        }
        let err = String::from_utf8_lossy(&d.stderr).into_owned();
        let unknown = unknown_field.captures(&err).map(|m| m[1].to_string());
        match unknown.filter(|u| fields.contains(&u.as_str())) {
            Some(u) => fields.retain(|f| *f != u),
            None => {
                // fallback: a gh failure with no message reads as a generic failure text
                let last = err.trim().lines().last().unwrap_or("gh repo list failed");
                return Err(last.chars().take(160).collect());
            }
        }
    }
    Err("gh repo list failed".into())
}

/// The body: each GitHub repo with its places on this machine, and the clones of anything else (job.py `repos_merge`).
fn merge(owner: &str, gh: &[Value], clones: &[Value]) -> Value {
    let mut places: HashMap<String, Vec<Value>> = HashMap::new();
    let mut used = vec![false; clones.len()];
    for (i, c) in clones.iter().enumerate() {
        // fallback: a clone with no GitHub remote has no owner key and is local only
        let key = normalize_github_remote(c["remote"].as_str()).unwrap_or_default().to_lowercase();
        if key.starts_with(&format!("{}/", owner.to_lowercase())) {
            places.entry(key).or_default().push(json!({"side": c["side"], "path": c["path"], "worktrees": c["worktrees"]}));
            used[i] = true;
        }
    }
    let mut sorted: Vec<&Value> = gh.iter().collect();
    // fallback: a repo with no push time sorts as the oldest
    sorted.sort_by(|a, b| b["pushedAt"].as_str().unwrap_or("").cmp(a["pushedAt"].as_str().unwrap_or(""))); // newest first; a stable sort keeps gh's order for equal times, as Python's reverse sort
    let repos: Vec<Value> = sorted
        .into_iter()
        .map(|r| {
            let parent = r.get("parent").filter(|p| p.is_object()).map(|p| {
                // fallback: a parent with no owner login reads as empty text
                let login = p["owner"]["login"].as_str().unwrap_or("");
                // fallback: a parent with no name reads as empty text
                format!("{login}/{}", p["name"].as_str().unwrap_or("")).trim_matches('/').to_string()
            });
            // fallback: a repo with no name has an empty place key
            let name = r["name"].as_str().unwrap_or("");
            // fallback: a repo with no description has an empty one, as Python
            json!({"name": r["name"], "description": r["description"].as_str().unwrap_or(""), "visibility": r["visibility"].as_str().unwrap_or("").to_lowercase(),
                   // fallback: a repo that is not marked as a fork is not one
                   "pushed": r["pushedAt"], "url": r["url"], "fork": r["isFork"].as_bool().unwrap_or(false), "parent": parent.filter(|p| !p.is_empty()),
                   // fallback: a repo with no homepage has an empty one, as Python
                   "homepage": r["homepageUrl"].as_str().unwrap_or(""), "places": places.get(&format!("{owner}/{name}").to_lowercase()).cloned().unwrap_or_default()})
        })
        .collect();
    // fallback: a clone with no remote shows an empty remote text, as Python does
    let local_only: Vec<Value> = clones.iter().enumerate().filter(|(i, _)| !used[*i]).map(|(_, c)| json!({"path": c["path"], "side": c["side"], "remote": clean_remote(c["remote"].as_str().unwrap_or(""))})).collect();
    json!({"repos": repos, "local_only": local_only})
}

#[derive(Default)]
struct State {
    t: f64,
    v: Option<Value>,
    busy: bool,
    /// Why the last scan failed; cleared by the next good one.
    err: Option<String>,
}

#[derive(Default)]
pub struct Repos {
    st: Mutex<State>,
}

impl Repos {
    /// The cached list, or `{"t": null}` until the first scan ends; a stale cache starts a scan on its own thread. A failed scan is tried
    /// again after 5 minutes and its cause is in `error` meanwhile.
    pub fn info(&self, app: &Arc<App>) -> Value {
        let Some(owner) = app.ctx.cfg.github_owner.clone() else {
            return json!({"t": null, "error": "no GitHub owner is configured (github_owner, JOB_GITHUB_OWNER)"});
        };
        let start = {
            let mut g = self.st.lock().expect("repos lock");
            let go = when::now() - g.t >= TTL_S && !g.busy;
            g.busy |= go;
            go
        };
        if start {
            let app = Arc::clone(app);
            let spawned = std::thread::Builder::new().name("repos".into()).spawn(move || {
                let r = gh_repo_list(&owner).map(|gh| merge(&owner, &gh, &local_scan(&spots(&app))));
                let mut g = app.repos.st.lock().expect("repos lock");
                g.busy = false;
                match r {
                    Ok(mut v) => {
                        g.t = when::now();
                        v["t"] = json!(g.t);
                        g.v = Some(v);
                        g.err = None;
                    }
                    Err(e) => {
                        eprintln!("job serve: repos scan: {e}");
                        g.t = when::now() - TTL_S + RETRY_S;
                        g.err = Some(e);
                    }
                }
            });
            if let Err(e) = spawned {
                let mut g = self.st.lock().expect("repos lock");
                g.busy = false;
                g.err = Some(format!("cannot start the repos scan: {e}"));
            }
        }
        let g = self.st.lock().expect("repos lock");
        // fallback: before the first scan ends the answer is the empty one, as Python
        let mut v = g.v.clone().unwrap_or_else(|| json!({"t": null}));
        if let Some(e) = &g.err {
            v["error"] = json!(e);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_merge_equals_the_python_one() {
        // the case and its answer come from job.py's own repos_merge (REPOS_OWNER set to "Owner1"), run on the same input:
        // python3 -c "import job; job.REPOS_OWNER='Owner1'; print(json.dumps(job.repos_merge(gh, clones), sort_keys=True))"
        let case: Value = serde_json::from_str(r#"{"clones": [{"path": "~/Code/alpha", "remote": "git@github.com:Owner1/alpha.git", "side": "WSL", "worktrees": 2}, {"path": "C:\\Users\\me\\Code\\alpha", "remote": "https://github.com/owner1/ALPHA", "side": "Windows", "worktrees": 0}, {"path": "~/Code/beta", "remote": "https://tok:en@github.com/Owner1/Beta.git", "side": "WSL", "worktrees": 0}, {"path": "~/Code/other", "remote": "https://user:pw@github.com/someone/else.git", "side": "WSL", "worktrees": 1}, {"path": "~/Code/nogit", "remote": null, "side": "WSL", "worktrees": 0}], "gh": [{"description": "The alpha", "homepageUrl": "https://a.example", "isFork": false, "name": "alpha", "parent": null, "pushedAt": "2026-12-01T10:00:00Z", "url": "https://github.com/Owner1/alpha", "visibility": "PUBLIC"}, {"description": null, "homepageUrl": null, "isFork": true, "name": "Beta", "parent": {"name": "beta", "owner": {"login": "up"}}, "pushedAt": "2026-12-10T10:00:00Z", "url": "https://github.com/Owner1/Beta", "visibility": "PRIVATE"}, {"description": "", "isFork": false, "name": "gamma", "parent": {"name": "x"}, "pushedAt": null, "url": "https://github.com/Owner1/gamma", "visibility": "internal"}], "out": {"local_only": [{"path": "~/Code/other", "remote": "https://github.com/someone/else.git", "side": "WSL"}, {"path": "~/Code/nogit", "remote": "", "side": "WSL"}], "repos": [{"description": "", "fork": true, "homepage": "", "name": "Beta", "parent": "up/beta", "places": [{"path": "~/Code/beta", "side": "WSL", "worktrees": 0}], "pushed": "2026-12-10T10:00:00Z", "url": "https://github.com/Owner1/Beta", "visibility": "private"}, {"description": "The alpha", "fork": false, "homepage": "https://a.example", "name": "alpha", "parent": null, "places": [{"path": "~/Code/alpha", "side": "WSL", "worktrees": 2}, {"path": "C:\\Users\\me\\Code\\alpha", "side": "Windows", "worktrees": 0}], "pushed": "2026-12-01T10:00:00Z", "url": "https://github.com/Owner1/alpha", "visibility": "public"}, {"description": "", "fork": false, "homepage": "", "name": "gamma", "parent": "x", "places": [], "pushed": null, "url": "https://github.com/Owner1/gamma", "visibility": "internal"}]}}"#).expect("the case is JSON");
        let got = merge("Owner1", case["gh"].as_array().expect("gh list"), case["clones"].as_array().expect("clones"));
        assert_eq!(got, case["out"]);
    }
}
