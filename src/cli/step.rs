//! `job step add|set|list|show`: a session's way to write its project's decision tree (`core/tree.rs`), and to survey every
//! project's (`list --all`). `ok` and `reply` are the user's; this command never writes them.

use super::args::{parse, Parsed, Stop, STEP_ADD, STEP_LIST, STEP_SET, STEP_SHOW};
use super::ctx::{Fail, Res};
use super::help;
use super::register::main_checkout;
use crate::core::config::Config;
use crate::core::tree::{self, Step, Tree, TreeError};
use crate::web::workspaces::project_objective;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const ONLY_USER: &str = "only the user sets this, by tapping on the project's map";

/// The options that set a string field of the same name.
const TEXTS: [&str; 11] = ["state", "short", "title", "question", "result", "tried", "found", "plan", "decides", "wait", "note"];

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job step: {m}"))
}

pub fn cmd_step(args: &[String]) -> Res<i32> {
    if args.iter().any(|a| ["--ok", "--reply"].iter().any(|f| a == f || a.starts_with(&format!("{f}=")))) {
        return Err(fail(ONLY_USER));
    }
    let spec = match args.first().map(String::as_str) {
        Some("add") => &STEP_ADD,
        Some("set") => &STEP_SET,
        Some("list") => &STEP_LIST,
        Some("show") => &STEP_SHOW,
        Some("-h" | "--help") => {
            print!("{}", help::help("step").expect("step has a help text"));
            return Ok(0);
        }
        _ => {
            eprint!("{}\njob step: error: choose add, set, list or show\n", help::help("step").expect("step has a help text").split("\n\n").next().expect("a split has a first piece"));
            return Err(Fail::Code(2));
        }
    };
    let p = match parse(spec, &args[1..], 0) {
        Ok(p) => p,
        Err(Stop::Help(t)) => {
            print!("{t}");
            return Ok(0);
        }
        Err(Stop::Usage(t)) => {
            eprint!("{t}");
            return Err(Fail::Code(2));
        }
    };
    if spec.cmd == "step list" {
        check_list(&p)?;
        if p.flag("all") {
            return list_all(&p);
        }
    }
    let dir = project(&p)?;
    match spec.cmd {
        "step add" => add(&dir, &p),
        "step set" => set(&dir, &p),
        "step list" => list(&dir, &p),
        _ => show(&dir, &p),
    }
}

/// `--project DIR`, else the git top level of the current folder.
pub(crate) fn project(p: &Parsed) -> Res<PathBuf> {
    if let Some(d) = p.val("project") {
        let d = PathBuf::from(d);
        return if d.is_dir() { Ok(d) } else { Err(fail(format!("--project {} is not a folder", d.display()))) };
    }
    let o = std::process::Command::new("git").args(["rev-parse", "--show-toplevel"]).output().map_err(|e| fail(format!("cannot run git: {e}")))?;
    if !o.status.success() {
        return Err(fail(format!("no git repository here (use --project DIR): {}", String::from_utf8_lossy(&o.stderr).trim())));
    }
    let top = String::from_utf8(o.stdout).map_err(|e| fail(format!("the git top level is not UTF-8: {e}")))?;
    Ok(PathBuf::from(top.trim_end_matches('\n')))
}

/// The fields the options name, in the order they are written to a new line.
fn fields(p: &Parsed) -> Res<Map<String, Value>> {
    let mut o = Map::new();
    if let Some(parent) = p.val("parent") {
        o.insert("parent".into(), if parent == "none" { Value::Null } else { json!(parent) });
    }
    if p.val("short").is_some_and(|v| !v.trim_end().ends_with('?')) {   // the map's labels read as questions (the user, 24 Dec 2026)
        return Err(fail("--short is the map's label: write it as a short question ending in \"?\", e.g. \"Can we fix the edge error?\""));
    }
    for k in TEXTS {
        if let Some(v) = p.val(k) {
            o.insert(k.into(), json!(v));
        }
    }
    if p.flag("reaches_others") {
        o.insert("reaches_others".into(), json!(true));
    }
    if p.flag("in_repo") {
        o.insert("in_repo".into(), json!(true));
    }
    if !p.all("option").is_empty() {
        o.insert("options".into(), json!(p.all("option")));
    }
    let (figs, captions) = (p.all("fig"), p.all("caption"));
    if figs.len() != captions.len() {
        return Err(fail(format!("each --fig takes one --caption: got {} --fig and {} --caption", figs.len(), captions.len())));
    }
    if !figs.is_empty() {
        o.insert("figs".into(), figs.iter().zip(&captions).map(|(path, caption)| json!({"path": path, "caption": caption})).collect());
    }
    if !p.all("after").is_empty() {
        o.insert("after".into(), json!(p.all("after")));
    }
    if !p.all("run").is_empty() {
        o.insert("runs".into(), json!(p.all("run")));
    }
    if let Some(d) = p.val("date") {
        o.insert("date".into(), json!(d));
    }
    Ok(o)
}

fn add(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let (Some(id), Some(_)) = (p.val("id"), p.val("parent")) else { return Err(fail("add needs --id and --parent (the first step takes --parent none)")) };
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    o.extend(fields(p)?);
    tree::add(dir, o).map_err(fail)?;
    println!("added {id}");
    Ok(0)
}

fn set(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let id = p.id();
    let new = fields(p)?;
    let (clear_wait, clear_reply, clear_after) = (p.flag("clear_wait"), p.flag("clear_reply"), p.flag("clear_after"));
    if clear_after && new.contains_key("after") {
        return Err(fail("--after replaces the list and --clear-after removes it: give one"));
    }
    if new.is_empty() && !clear_wait && !clear_reply && !clear_after {
        return Err(fail("nothing to change"));
    }
    let mut removed: Vec<&str> = vec![];
    tree::update(dir, id, |o| {
        let mut drop_key = |o: &mut Map<String, Value>, k: &'static str| {
            if o.shift_remove(k).is_some() {
                removed.push(k);
            }
        };
        let was_planned = o.get("state").and_then(Value::as_str) == Some("planned");
        let state = new.get("state").and_then(Value::as_str);
        if was_planned && matches!(state, Some("kept" | "dead")) && !new.contains_key("result") {
            return Err(TreeError::Refused("a planned step that becomes kept or dead needs --result".into()));
        }
        // an approval is of the plan the user read
        if ["title", "short", "question", "note", "plan", "decides", "reaches_others"].iter().any(|k| new.get(*k).is_some_and(|v| o.get(*k) != Some(v))) {
            drop_key(o, "ok");
        }
        // `in_repo` is said of one plan: a new plan needs the flag again
        if !new.contains_key("in_repo") && ["plan", "decides"].iter().any(|k| new.get(*k).is_some_and(|v| o.get(*k) != Some(v))) {
            drop_key(o, "in_repo");
        }
        if was_planned && state.is_some_and(|s| s != "planned") {
            drop_key(o, "plan");
            drop_key(o, "decides");
        }
        if clear_reply {
            drop_key(o, "reply");
        }
        if clear_after {
            drop_key(o, "after");
        }
        if clear_wait {
            drop_key(o, "wait");
            drop_key(o, "options");
        }
        if new.contains_key("wait") && o.contains_key("reply") {
            return Err(TreeError::Refused("this step holds the user's reply, which would hide a new question: read it, then add --clear-reply".into()));
        }
        o.extend(new.clone());
        Ok(())
    })
    .map_err(fail)?;
    if removed.is_empty() {
        println!("set {id}");
    } else {
        println!("set {id}; removed {}", removed.join(", "));
    }
    Ok(0)
}

fn flags(s: &Step) -> String {
    let marks = [(s.obj.contains_key("ok"), "ok"), (s.waiting(), "waiting"), (s.obj.contains_key("reply"), "answered")];
    let by = s.obj.get("ok").and_then(|ok| ok["by"].as_str());
    marks
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| match by.filter(|_| *name == "ok") {
            Some(by) => format!(" [ok: {by}]"),
            None => format!(" [{name}]"),
        })
        .collect()
}

fn check_list(p: &Parsed) -> Res<()> {
    let filtered = ["planned", "waiting", "answered"].iter().any(|f| p.flag(f));
    if p.flag("all") && (filtered || p.val("project").is_some()) {
        return Err(fail("--all takes only --ready and --json"));
    }
    if p.flag("ready") && filtered {
        return Err(fail("--ready takes no --planned, --waiting or --answered"));
    }
    Ok(())
}

/// `id  state  question [marks]`, the line of a step in every listing.
fn line(s: &Step) -> String {
    let what = s.text("question").or_else(|| s.text("title")).expect("a parsed step has a title");
    format!("{}  {}  {what}{}", s.id(), s.text("state").expect("a parsed step has a state"), flags(s))
}

fn waits_on(held: &[&Step]) -> String {
    let each: Vec<String> = held.iter().map(|s| format!("{} ({})", s.id(), s.text("state").expect("a parsed step has a state"))).collect();
    format!("waits on {}", each.join(", "))
}

/// The approved planned steps, each with the steps that hold it (none: it is ready).
fn approved(tree: &Tree) -> Vec<(&Step, Vec<&Step>)> {
    tree.steps.iter().filter(|s| s.approved()).map(|s| (s, tree.held_by(s))).collect()
}

/// `--ready` as text: the ready steps first, then each held one with what it waits on.
fn ready_lines(tree: &Tree) -> Vec<String> {
    let (ready, held): (Vec<_>, Vec<_>) = approved(tree).into_iter().partition(|(_, h)| h.is_empty());
    ready.iter().map(|(s, _)| line(s)).chain(held.iter().map(|(s, h)| format!("{}  {}", line(s), waits_on(h)))).collect()
}

/// `--ready` as data: `{"ready": [step], "not_ready": [step + "waits_on": [{id, state}]]}`.
fn ready_json(tree: &Tree) -> Map<String, Value> {
    let (mut ready, mut not_ready) = (vec![], vec![]);
    for (s, held) in approved(tree) {
        let mut o = s.obj.clone();
        if held.is_empty() {
            ready.push(Value::Object(o));
        } else {
            o.insert("waits_on".into(), held.iter().map(|h| json!({"id": h.id(), "state": h.text("state")})).collect());
            not_ready.push(Value::Object(o));
        }
    }
    Map::from_iter([("ready".to_string(), Value::Array(ready)), ("not_ready".to_string(), Value::Array(not_ready))])
}

fn list(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let tree = tree::load(dir).map_err(fail)?;
    if p.flag("ready") {
        if p.flag("json") {
            println!("{}", Value::Object(ready_json(&tree)));
        } else {
            let lines = ready_lines(&tree);
            if lines.is_empty() {
                println!("no approved planned step");
            }
            lines.iter().for_each(|l| println!("{l}"));
        }
        return Ok(0);
    }
    let shown: Vec<&Step> = tree
        .steps
        .iter()
        .filter(|s| !p.flag("planned") || s.text("state") == Some("planned"))
        .filter(|s| !p.flag("waiting") || s.waiting())
        .filter(|s| !p.flag("answered") || s.obj.contains_key("reply"))
        .collect();
    if p.flag("json") {
        println!("{}", Value::Array(shown.iter().map(|s| Value::Object(s.obj.clone())).collect()));
        return Ok(0);
    }
    shown.iter().for_each(|s| println!("{}", line(s)));
    Ok(0)
}

/// The folders under the project roots, as `--all` reports them.
struct Survey {
    /// Each project with a tree file: its name, folder, and tree or what is wrong with it.
    trees: Vec<(String, PathBuf, Result<Tree, String>)>,
    no_tree: Vec<String>,
    no_objective: Vec<String>,
}

/// Every folder one level under a project root, hidden ones left out, and a git worktree whose main checkout is one of them left
/// out. A name that two roots hold is shown as its path.
fn survey() -> Res<Survey> {
    let cfg = Config::load()?;
    let mut dirs: Vec<PathBuf> = vec![];
    for root in &cfg.project_roots {
        let cannot = |e: std::io::Error| fail(format!("cannot list the project root {}: {e}", root.display()));
        let mut here = vec![];
        for entry in std::fs::read_dir(root).map_err(cannot)? {
            let entry = entry.map_err(cannot)?;
            if !entry.file_name().to_string_lossy().starts_with('.') && entry.path().is_dir() {
                here.push(entry.path().canonicalize().map_err(cannot)?);
            }
        }
        here.sort();
        dirs.extend(here);
    }
    let mut listed = HashSet::new();
    dirs.retain(|d| listed.insert(d.clone())); // a link or a second root may name one folder twice
    let mut own = vec![];
    for d in dirs {
        // only a worktree (or a submodule) has a `.git` file
        if d.join(".git").is_file() && main_checkout("job step", &d)?.is_some_and(|main| main != d && listed.contains(&main)) {
            continue;
        }
        own.push(d);
    }
    let name = |d: &Path| d.file_name().expect("a folder in a root has a name").to_string_lossy().into_owned();
    let mut count: HashMap<String, usize> = HashMap::new();
    own.iter().for_each(|d| *count.entry(name(d)).or_default() += 1);
    let mut out = Survey { trees: vec![], no_tree: vec![], no_objective: vec![] };
    for d in own {
        let n = if count[&name(&d)] > 1 { d.display().to_string() } else { name(&d) };
        if project_objective(&d).is_none() {
            out.no_objective.push(n.clone());
        }
        match tree::load(&d) {
            Err(TreeError::NoFile) => out.no_tree.push(n),
            found => out.trees.push((n, d, found.map_err(|e| e.to_string()))),
        }
    }
    Ok(out)
}

/// `list --all`: a block per project, then the gaps. A tree that cannot be read is named in its block and the exit code is 1.
fn list_all(p: &Parsed) -> Res<i32> {
    let survey = survey()?;
    let (ready, json) = (p.flag("ready"), p.flag("json"));
    let mut data = vec![];
    let mut broken = false;
    for (name, dir, found) in &survey.trees {
        let mut o = Map::from_iter([("project".to_string(), json!(name)), ("path".to_string(), json!(dir))]);
        match found {
            Err(e) => {
                broken = true;
                o.insert("error".into(), json!(e));
                if !json {
                    println!("{name}\n  {e}");
                }
            }
            Ok(tree) if ready => {
                let lines = ready_lines(tree);
                if lines.is_empty() {
                    continue;
                }
                o.extend(ready_json(tree));
                if !json {
                    println!("{name}");
                    lines.iter().for_each(|l| println!("  {l}"));
                }
            }
            Ok(tree) => {
                let count = |state| tree.steps.iter().filter(|s| s.text("state") == Some(state)).count();
                let shown: Vec<&Step> = tree.steps.iter().filter(|s| matches!(s.text("state"), Some("open" | "planned")) || s.waiting()).collect();
                o.insert("kept".into(), json!(count("kept")));
                o.insert("dead".into(), json!(count("dead")));
                o.insert("steps".into(), shown.iter().map(|s| Value::Object(s.obj.clone())).collect());
                if !json {
                    println!("{name}  (kept {}, dead {})", count("kept"), count("dead"));
                    shown.iter().for_each(|s| println!("  {}", line(s)));
                }
            }
        }
        data.push(Value::Object(o));
    }
    if json {
        println!("{}", json!({"projects": data, "no_tree": survey.no_tree, "no_objective": survey.no_objective}));
    } else {
        let names = |v: &[String]| if v.is_empty() { "none".to_string() } else { v.join(", ") };
        println!("no tree: {}; no Objective: {}", names(&survey.no_tree), names(&survey.no_objective));
    }
    Ok(i32::from(broken))
}

fn show(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let tree = tree::load(dir).map_err(fail)?;
    let s = tree.step(p.id()).ok_or_else(|| fail(TreeError::NoStep(p.id().to_string())))?;
    if p.flag("json") {
        println!("{}", Value::Object(s.obj.clone()));
        return Ok(0);
    }
    for (k, v) in &s.obj {
        match v {
            Value::String(t) => println!("{k}: {t}"),
            other => println!("{k}: {other}"),
        }
    }
    Ok(0)
}
