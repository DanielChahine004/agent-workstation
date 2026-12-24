//! `job step add|set|list|show`: a session's way to write its project's decision tree (`core/tree.rs`). `ok` and `reply` are the
//! user's; this command never writes them.

use super::args::{parse, Parsed, Stop, STEP_ADD, STEP_LIST, STEP_SET, STEP_SHOW};
use super::ctx::{Fail, Res};
use super::help;
use crate::core::tree::{self, Step, TreeError};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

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
    let dir = project(&p)?;
    match spec.cmd {
        "step add" => add(&dir, &p),
        "step set" => set(&dir, &p),
        "step list" => list(&dir, &p),
        _ => show(&dir, &p),
    }
}

/// `--project DIR`, else the git top level of the current folder.
fn project(p: &Parsed) -> Res<PathBuf> {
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
    let (clear_wait, clear_reply) = (p.flag("clear_wait"), p.flag("clear_reply"));
    if new.is_empty() && !clear_wait && !clear_reply {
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
        if ["title", "short", "question", "note", "plan", "decides"].iter().any(|k| new.get(*k).is_some_and(|v| o.get(*k) != Some(v))) {
            drop_key(o, "ok");
        }
        if was_planned && state.is_some_and(|s| s != "planned") {
            drop_key(o, "plan");
            drop_key(o, "decides");
        }
        if clear_reply {
            drop_key(o, "reply");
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

fn list(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let tree = tree::load(dir).map_err(fail)?;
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
    for s in shown {
        let what = s.text("question").or_else(|| s.text("title")).expect("a parsed step has a title");
        println!("{}  {}  {what}{}", s.id(), s.text("state").expect("a parsed step has a state"), flags(s));
    }
    Ok(0)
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
