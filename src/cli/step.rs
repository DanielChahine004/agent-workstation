//! `job step add|set|list|show|sources`: a session's way to write its project's decision tree (`core/tree.rs`), and to survey every
//! project's (`list --all`). `ok` and `reply` are the user's; this command never writes them.

use crate::core::session::SessionId;
use super::args::{parse, Parsed, Stop, STEP_ADD, STEP_LIST, STEP_SET, STEP_SHOW, STEP_SOURCES};
use super::ctx::{Fail, Res};
use super::help;
use super::numtrail;
use super::ctx::Ctx;
use super::held::needs_ok;
use super::register::main_checkout;
use super::evidence::{self, Gap};
use super::facts::{records, step_facts, Placed, Project, Records, StepFacts};
use crate::core::record::JobRecord;
use crate::core::when;
use crate::run::control::reconcile;
use crate::core::aside::{self, Change, Condition, Watch};
use crate::core::config::Config;
use crate::core::tree::{self, Save, Step, Tree, TreeError};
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
        Some("sources") => &STEP_SOURCES,
        Some("-h" | "--help") => {
            print!("{}", help::help("step").expect("step has a help text"));
            return Ok(0);
        }
        _ => {
            eprint!("{}\njob step: error: choose add, set, list, show or sources\n", help::help("step").expect("step has a help text").split("\n\n").next().expect("a split has a first piece"));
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
        "step sources" => sources(&dir, &p),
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

/// The fields the options name, in the order they are written to a new line, and every rule the options break.
fn fields(p: &Parsed) -> Res<(Map<String, Value>, Vec<String>)> {
    let mut o = Map::new();
    let mut bad: Vec<String> = vec![];
    if let Some(parent) = p.val("parent") {
        o.insert("parent".into(), if parent == "none" { Value::Null } else { json!(parent) });
    }
    if p.val("short").is_some_and(|v| !v.trim_end().ends_with('?')) {   // the map's labels read as questions (the user, 24 Dec 2026)
        bad.push("\"short\" is the map's label: write it as a short question ending in \"?\", e.g. \"Can we fix the edge error?\"".into());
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
        bad.push(format!("each --fig takes one --caption: got {} --fig and {} --caption", figs.len(), captions.len()));
    }
    if !figs.is_empty() {
        o.insert("figs".into(), figs.iter().zip(&captions).map(|(path, caption)| json!({"path": path, "caption": caption})).collect());
    }
    if !p.all("after").is_empty() {
        o.insert("after".into(), json!(p.all("after")));
    }
    if !p.all("revises").is_empty() {
        o.insert("revises".into(), json!(p.all("revises")));
    }
    for (opt, key) in [("run", "runs"), ("file", "files"), ("commit", "commits")] {
        if !p.all(opt).is_empty() {
            o.insert(key.into(), json!(p.all(opt)));
        }
    }
    let mut notes = Map::new();
    for n in p.all("run_note") {
        let Some((id, why)) = n.split_once('=').filter(|(id, why)| !id.is_empty() && evidence::says_something(why)) else {
            bad.push(format!("--run-note takes ID=WHY with a reason in words, got {n:?}"));
            continue;
        };
        notes.insert(id.into(), json!({"why": why, "at": tree::now_iso().map_err(fail)?}));
    }
    if !notes.is_empty() {
        o.insert("run_notes".into(), Value::Object(notes));
    }
    if let Some(d) = p.val("date") {
        o.insert("date".into(), json!(d));
    }
    Ok((o, bad))
}

/// The refusal of a write: one line for each rule broken.
fn refusal(id: &str, step: &Map<String, Value>, bad: &[String]) -> TreeError {
    let what = if evidence::answered(step) { "answered" } else { "written" };
    TreeError::Refused(format!("step \"{id}\" is not {what}:\n  {}", bad.join("\n  ")))
}

fn save(p: &Parsed) -> Save {
    if p.flag("dry_run") {
        Save::DryRun
    } else {
        Save::Write
    }
}

/// The dry run's report: the line on stdout, as it would stand in the file.
fn would_write(line: &str) {
    eprintln!("job step: dry run, nothing is written; the step would be:");
    println!("{line}");
}

/// `dir` as one word of a shell command.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The line that names the commit, when git tracks the tree file and it differs from HEAD; None when it is untracked, ignored,
/// clean or in no repository. `Err`: git could not tell.
fn commit_hint(dir: &Path) -> Result<Option<String>, String> {
    let dir = dir.canonicalize().map_err(|e| format!("{}: {e}", dir.display()))?;
    let o = std::process::Command::new("git").arg("-C").arg(&dir).args(["--no-optional-locks", "status", "--porcelain", "--untracked-files=all", "--", tree::FILE])
        .env_remove("GIT_DIR").env_remove("GIT_COMMON_DIR").env_remove("GIT_WORK_TREE").env("LC_ALL", "C").output().map_err(|e| format!("cannot run git: {e}"))?;
    if !o.status.success() {
        let why = String::from_utf8_lossy(&o.stderr).trim().to_string();
        return if why.contains("not a git repository") { Ok(None) } else { Err(why) };
    }
    let status = String::from_utf8_lossy(&o.stdout);
    if status.is_empty() || status.starts_with("??") {
        return Ok(None);
    }
    let d = shell_word(dir.to_str().ok_or_else(|| format!("{} is not UTF-8", dir.display()))?);
    let f = tree::FILE;
    Ok(Some(format!("job step: {f} is not committed: git -C {d} add {f} && git -C {d} commit -m 'plan: update the tree' {f}")))
}

/// Said once after a write, on stderr: stdout is what scripts read. The write is done, so git's failure is told, not returned.
fn name_the_commit(dir: &Path) {
    match commit_hint(dir) {
        Ok(Some(line)) => eprintln!("{line}"),
        Ok(None) => {}
        Err(why) => eprintln!("job step: written, but whether {} is committed cannot be told: {why}", tree::FILE),
    }
}

fn add(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let (Some(id), Some(_)) = (p.val("id"), p.val("parent")) else { return Err(fail("add needs --id and --parent (the first step takes --parent none)")) };
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    let (mut new, mut bad) = fields(p)?;
    // before the tree's lock is taken: the resolver may run for seconds
    let mut trail = numtrail::fill(dir, &mut new).map_err(fail)?;
    o.extend(new);
    trail.keep(&mut o).map_err(fail)?;
    let given = take_notes(&mut o);
    if o.contains_key("wait") {
        set_filer(&mut o);
    }
    let save = save(p);
    let line = tree::add_as(dir, save, |tree| {
        bad.extend(evidence::settle_notes(&mut o, given).err());
        bad.extend(tree::violations(tree, &o, true));
        bad.extend(unshown(dir, &o).map_err(|f| TreeError::Refused(super::ctx::describe(&f)))?);
        if !bad.is_empty() {
            return Err(refusal(id, &o, &bad));
        }
        Ok(o)
    })
    .map_err(fail)?;
    if save == Save::DryRun {
        would_write(&line);
    } else {
        println!("added {id}");
        trail.report.iter().for_each(|l| println!("{l}"));
        name_the_commit(dir);
    }
    Ok(0)
}

/// `filed_by` of a step whose `wait` is being set or changed: the calling session, else nobody.
fn set_filer(o: &mut Map<String, Value>) {
    match SessionId::calling() {
        Some(s) => {
            o.insert("filed_by".into(), json!(s));
        }
        None => {
            o.shift_remove("filed_by");
        }
    }
}

/// The change the `--aside-*` and `--watch` options ask for, if any.
pub(crate) fn aside_change(p: &Parsed) -> Result<Option<Change>, String> {
    let (until, event, back) = (p.val("aside_until"), p.val("aside_when"), p.val("aside_back"));
    let watch = p.val("watch").map(Watch::parse).transpose()?;
    match (until, event, back, watch) {
        (None, None, None, None) => Ok(None),
        (None, None, None, Some(w)) => Ok(Some(Change::Watch(w))),
        (None, None, Some(why), None) => Ok(Some(Change::Back(why.to_string()))),
        (_, _, Some(_), _) => Err("--aside-back goes alone".into()),
        (u, e, None, w) => Ok(Some(Change::Put(Condition::from_parts(u, e)?, w))),
    }
}

/// What `set` prints after an aside change.
pub(crate) fn aside_said(id: &str, a: &aside::Aside) -> String {
    match (&a.back, a.until, &a.when) {
        (Some(why), ..) => format!("{id} is back: {why}"),
        (None, Some(d), _) => format!("{id} is put aside until {}", d.label()),
        (None, None, w) => format!("{id} is put aside until {}; watched by the {}", w.as_deref().unwrap_or_default(), if a.watch == Some(Watch::Session) { "session" } else { "user" }), // fallback: a checked record that is away has one of the two
    }
}

fn take_notes(o: &mut Map<String, Value>) -> Map<String, Value> {
    match o.shift_remove("run_notes") {
        Some(Value::Object(notes)) => notes,
        _ => Map::new(),
    }
}

/// `cli::evidence::gaps` with the job records as they are now; they are read only for a step that names a run.
fn gaps_now(dir: &Path, step: &Map<String, Value>) -> Res<Vec<Gap>> {
    let ctx = Ctx::load()?;
    let found = if step.contains_key("runs") { records(&ctx)? } else { Records::default() };
    evidence::gaps(dir, step, &found, &mut Project::of(&ctx, dir)?)
}

/// The rules of `cli::evidence` on the step as it is about to be written: every gap, each as a line.
fn unshown(dir: &Path, step: &Map<String, Value>) -> Res<Vec<String>> {
    Ok(gaps_now(dir, step)?.iter().map(Gap::to_string).collect())
}

fn set(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let id = p.id();
    let (mut new, mut bad) = fields(p)?;
    let save = save(p);
    let (clear_wait, clear_reply, clear_after) = (p.flag("clear_wait"), p.flag("clear_reply"), p.flag("clear_after"));
    if clear_after && new.contains_key("after") {
        return Err(fail("--after replaces the list and --clear-after removes it: give one"));
    }
    let clear_revises = p.flag("clear_revises");
    if clear_revises && new.contains_key("revises") {
        return Err(fail("--revises replaces the list and --clear-revises removes it: give one"));
    }
    if let Some(change) = aside_change(p).map_err(fail)? {
        if !new.is_empty() || !bad.is_empty() || clear_wait || clear_reply || clear_after || clear_revises {
            return Err(fail("give the aside options on their own"));
        }
        let (a, line) = tree::set_aside_as(dir, id, change, crate::core::when::now(), save).map_err(fail)?;
        if save == Save::DryRun {
            would_write(&line);
        } else {
            println!("{}", aside_said(id, &a));
            name_the_commit(dir);
        }
        return Ok(0);
    }
    if new.is_empty() && bad.is_empty() && !clear_wait && !clear_reply && !clear_after && !clear_revises {
        return Err(fail("nothing to change"));
    }
    let mut trail = numtrail::fill(dir, &mut new).map_err(fail)?;
    let notes = take_notes(&mut new);
    let mut removed: Vec<&str> = vec![];
    let mut held_on: Vec<String> = vec![];
    let line = tree::update_as(dir, id, save, |tree, o| {
        if clear_wait || clear_reply {
            tree::keep_asked(o)?; // before the question, its options or the answer go
        }
        let mut drop_key = |o: &mut Map<String, Value>, k: &'static str| {
            if o.shift_remove(k).is_some() {
                removed.push(k);
            }
        };
        let before = o.clone();
        // a write that answers: it changes the state, the result or what shows it
        let answers = !notes.is_empty() || ["state", "result", "runs", "files", "commits", "figs"].iter().any(|k| new.get(*k).is_some_and(|v| before.get(*k) != Some(v)));
        let was_planned = o.get("state").and_then(Value::as_str) == Some("planned");
        let state = new.get("state").and_then(Value::as_str);
        if was_planned && matches!(state, Some("kept" | "dead")) && !new.contains_key("result") {
            bad.push("a planned step that becomes kept or dead needs --result".into());
        }
        // an approval is of the plan the user read and of what it decides; a plan newly said to reach others is approved again
        let newly_reaches = new.get("reaches_others") == Some(&Value::Bool(true)) && o.get("reaches_others") != Some(&Value::Bool(true));
        if newly_reaches || ["plan", "decides"].iter().any(|k| new.get(*k).is_some_and(|v| o.get(*k) != Some(v))) {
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
            tree::keep_reply_time(o);
            drop_key(o, "reply");
        }
        if clear_after {
            drop_key(o, "after");
        }
        if clear_revises {
            drop_key(o, "revises");
        }
        if clear_wait {
            // an answer recorded before replies named their question keeps naming it
            if let Some(question) = o.get("wait").cloned() {
                if let Some(reply) = o.get_mut("reply").and_then(Value::as_object_mut) {
                    reply.insert("to".into(), question);
                }
            }
            drop_key(o, "wait");
            drop_key(o, "options");
        }
        if clear_wait || new.contains_key("wait") {
            drop_key(o, "aside"); // it was said of the question that was there
        }
        if new.contains_key("wait") && o.contains_key("reply") {
            bad.push("this step holds the user's reply, which would hide a new question: read it, then add --clear-reply".into());
        }
        tree::keep_old_answer(o, &new)?;
        if new.get("wait").is_some_and(|w| o.get("wait") != Some(w)) {
            set_filer(o);
        }
        o.extend(new.clone());
        trail.keep(o).map_err(TreeError::Refused)?;
        if new.contains_key("runs") {
            let found = Ctx::load().and_then(|ctx| records(&ctx)).map_err(|f| TreeError::Refused(super::ctx::describe(&f)))?;
            let runs = o.get_mut("runs").and_then(Value::as_array_mut).expect("--run makes a list");
            for (run, how) in evidence::must_keep(&before, id, &found) {
                if !runs.iter().any(|r| r.as_str() == Some(&run.0)) {
                    held_on.push(format!("kept run {} (ended {how}): a run that did not finish stays on its step", run.0));
                    runs.push(json!(run.0));
                }
            }
        }
        bad.extend(evidence::settle_notes(o, notes).err());
        bad.extend(tree::violations(Some(tree), o, false));
        // an old answer that shows nothing may still be edited, as long as the edit does not answer it anew
        let told = |f: Fail| TreeError::Refused(super::ctx::describe(&f));
        if answers || !evidence::answered(&before) || gaps_now(dir, &before).map_err(told)?.is_empty() {
            bad.extend(unshown(dir, o).map_err(told)?);
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(refusal(id, o, &bad))
        }
    })
    .map_err(fail)?;
    if save == Save::DryRun {
        would_write(&line);
        if !removed.is_empty() {
            eprintln!("job step: would remove {}", removed.join(", "));
        }
        held_on.iter().for_each(|k| eprintln!("job step: {k}"));
        return Ok(0);
    }
    if removed.is_empty() {
        println!("set {id}");
    } else {
        println!("set {id}; removed {}", removed.join(", "));
    }
    held_on.iter().for_each(|k| println!("{k}"));
    trail.report.iter().for_each(|l| println!("{l}"));
    name_the_commit(dir);
    Ok(0)
}

fn flags(s: &Step) -> String {
    let marks = [(s.obj.contains_key("ok"), "ok"), (s.waiting(), "waiting"), (s.obj.contains_key("reply"), "answered")];
    let by = s.obj.get("ok").and_then(|ok| ok["by"].as_str());
    let today = aside::clock(crate::core::when::now()).map(|c| c.0);
    let away = s.aside().filter(|a| today.as_ref().is_ok_and(|t| a.back_reason(*t).is_none()));
    let away = away.map(|a| match (a.until, a.when) {
        (Some(d), _) => format!(" [aside until {}]", d.label()),
        (None, w) => format!(" [aside until {}]", w.unwrap_or_default()), // fallback: a checked record that is away has one of the two
    });
    let marks: String = marks
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| match by.filter(|_| *name == "ok") {
            Some(by) => format!(" [ok: {by}]"),
            None => format!(" [{name}]"),
        })
        .collect();
    marks + &away.unwrap_or_default() // fallback: a step that is not aside adds no mark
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

/// A job that is at work for a step: live, or held and free to start by itself.
fn going(j: &JobRecord) -> bool {
    j.is_live() || (j.state() == "held" && !needs_ok(j))
}

/// Every job that is at work for some step, oldest first.
fn going_jobs() -> Res<Vec<JobRecord>> {
    let ctx = Ctx::load()?;
    let mut jobs = ctx.jobs()?;
    jobs.retain(|j| going(j) && j.str("step").is_some_and(|s| s != "none"));
    if !jobs.is_empty() {
        reconcile(&ctx.state, ctx.be()?, &mut jobs)?; // a job that died unseen holds no step
        jobs.retain(going);
    }
    Ok(jobs)
}

/// Step id -> `(job id, state)` for each approved step of the tree in `dir` that a job is at work for (a running one is named
/// before others).
fn runs_of(dir: &Path, tree: &Tree, jobs: &[JobRecord]) -> Res<HashMap<String, (String, String)>> {
    let mut runs: HashMap<String, (String, String)> = HashMap::new();
    if jobs.is_empty() {
        return Ok(runs);
    }
    let mut project = Project::of(&Ctx::load()?, dir)?;
    for (s, _) in approved(tree) {
        for j in jobs.iter().filter(|j| j.str("step") == Some(s.id())) {
            if project.place(j) == Placed::Here && (j.state() == "running" || !runs.contains_key(s.id())) {
                runs.insert(s.id().to_string(), (j.id().to_string(), j.state().to_string()));
            }
        }
    }
    Ok(runs)
}

/// `%Y-%m-%d %H:%M` local.
fn last_time(f: &StepFacts) -> Res<Option<String>> {
    f.last.map(|t| when::format_in(t.0, &when::local_zone(), "%Y-%m-%d %H:%M")).transpose().map_err(Into::into)
}

/// What follows a step's line: `  · 3 done, 1 failed · last 2026-01-01 10:00`; empty without facts.
fn facts_tail(facts: Option<&StepFacts>) -> Res<String> {
    let Some(f) = facts else { return Ok(String::new()) };
    let mut tail = String::new();
    if !f.counts().is_empty() {
        tail += &format!("  · {}", f.counts());
    }
    if let Some(t) = last_time(f)? {
        tail += &format!("  · last {t}");
    }
    Ok(tail)
}

/// The step's object with its `facts`, `revised_by` (the steps that changed its answer) and, for an answer that shows nothing,
/// `unproven`: why.
fn with_facts(tree: &Tree, s: &Step, facts: &HashMap<String, StepFacts>, unproven: &Unproven) -> Value {
    let mut o = s.obj.clone();
    if let Some(f) = facts.get(s.id()) {
        o.insert("facts".into(), f.json());
    }
    if let Some(why) = unproven.get(s.id()) {
        o.insert("unproven".into(), json!(why));
    }
    let by: Vec<&str> = tree.revised_by(s.id()).collect();
    if !by.is_empty() {
        o.insert("revised_by".into(), json!(by));
    }
    Value::Object(o)
}

/// Step id -> why `job step` would refuse to write its answer now.
pub(crate) type Unproven = HashMap<String, Vec<String>>;

pub(crate) fn unproven(ctx: &Ctx, dir: &Path, steps: &[&Step], found: &Records) -> Res<Unproven> {
    let mut project = Project::of(ctx, dir)?;
    let mut all = Unproven::new();
    for s in steps.iter().filter(|s| evidence::answered(&s.obj)) {
        let gaps = evidence::gaps(dir, &s.obj, found, &mut project)?;
        if !gaps.is_empty() {
            all.insert(s.id().to_string(), gaps.iter().map(Gap::to_string).collect());
        }
    }
    Ok(all)
}

fn unproven_line(steps: &[&Step], bad: &Unproven) -> String {
    let ids: Vec<&str> = steps.iter().map(|s| s.id()).filter(|id| bad.contains_key(*id)).collect();
    format!("answered with no evidence that holds: {}: {}", ids.len(), ids.join(", "))
}

/// `--ready` as text: the ready steps first, then each other approved one with what it waits on.
fn ready_lines(tree: &Tree, runs: &HashMap<String, (String, String)>) -> Vec<String> {
    let (ready, other): (Vec<_>, Vec<_>) = approved(tree).into_iter().partition(|(s, h)| h.is_empty() && !runs.contains_key(s.id()));
    let why = |s: &Step, held: &[&Step]| {
        let steps = (!held.is_empty()).then(|| waits_on(held));
        let run = runs.get(s.id()).map(|(id, state)| format!("run {id} is going ({state})"));
        steps.into_iter().chain(run).collect::<Vec<_>>().join("; ")
    };
    ready.iter().map(|(s, _)| line(s)).chain(other.iter().map(|(s, h)| format!("{}  {}", line(s), why(s, h)))).collect()
}

/// `--ready` as data: `{"ready": [step], "not_ready": [step + "waits_on": [{id, state}] + "run": {id, state} if a job is at work]}`.
fn ready_json(tree: &Tree, runs: &HashMap<String, (String, String)>) -> Map<String, Value> {
    let (mut ready, mut not_ready) = (vec![], vec![]);
    for (s, held) in approved(tree) {
        let mut o = s.obj.clone();
        let run = runs.get(s.id());
        if held.is_empty() && run.is_none() {
            ready.push(Value::Object(o));
        } else {
            o.insert("waits_on".into(), held.iter().map(|h| json!({"id": h.id(), "state": h.text("state")})).collect());
            if let Some((id, state)) = run {
                o.insert("run".into(), json!({"id": id, "state": state}));
            }
            not_ready.push(Value::Object(o));
        }
    }
    Map::from_iter([("ready".to_string(), Value::Array(ready)), ("not_ready".to_string(), Value::Array(not_ready))])
}

fn list(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let tree = tree::load(dir).map_err(fail)?;
    if p.flag("ready") {
        let runs = runs_of(dir, &tree, &going_jobs()?)?;
        if p.flag("json") {
            println!("{}", Value::Object(ready_json(&tree, &runs)));
        } else {
            let lines = ready_lines(&tree, &runs);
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
    let ctx = Ctx::load()?;
    let found = records(&ctx)?;
    let facts = step_facts(&ctx, dir, &tree, &found.jobs)?;
    let bad = unproven(&ctx, dir, &shown, &found)?;
    if p.flag("json") {
        found.warnings().iter().for_each(|w| eprintln!("job step: {w}"));
        println!("{}", Value::Array(shown.iter().map(|s| with_facts(&tree, s, &facts, &bad)).collect()));
        return Ok(0);
    }
    for s in &shown {
        let mark = if bad.contains_key(s.id()) { " [no evidence]" } else { "" };
        println!("{}{mark}{}", line(s), facts_tail(facts.get(s.id()))?);
    }
    if !bad.is_empty() {
        println!("{}", unproven_line(&shown, &bad));
    }
    found.warnings().iter().for_each(|w| println!("{w}"));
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
    let jobs = if ready { going_jobs()? } else { vec![] };
    let ctx = Ctx::load()?;
    let job_records = if ready { Records::default() } else { records(&ctx)? };
    job_records.warnings().iter().for_each(|w| eprintln!("job step: {w}"));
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
                let runs = runs_of(dir, tree, &jobs)?;
                let lines = ready_lines(tree, &runs);
                if lines.is_empty() {
                    continue;
                }
                o.extend(ready_json(tree, &runs));
                if !json {
                    println!("{name}");
                    lines.iter().for_each(|l| println!("  {l}"));
                }
            }
            Ok(tree) => {
                let count = |state| tree.steps.iter().filter(|s| s.text("state") == Some(state)).count();
                let shown: Vec<&Step> = tree.steps.iter().filter(|s| matches!(s.text("state"), Some("open" | "planned")) || s.waiting()).collect();
                let facts = step_facts(&ctx, dir, tree, &job_records.jobs)?;
                let every: Vec<&Step> = tree.steps.iter().collect();
                let bad = unproven(&ctx, dir, &every, &job_records)?;
                o.insert("kept".into(), json!(count("kept")));
                o.insert("dead".into(), json!(count("dead")));
                o.insert("steps".into(), shown.iter().map(|s| with_facts(tree, s, &facts, &bad)).collect());
                if !json {
                    println!("{name}  (kept {}, dead {})", count("kept"), count("dead"));
                    for s in &shown {
                        println!("  {}{}", line(s), facts_tail(facts.get(s.id()))?);
                    }
                    if !bad.is_empty() {
                        println!("  {}", unproven_line(&every, &bad));
                    }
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

/// The stored sources of a step's numbers, one JSON list.
fn sources(dir: &Path, p: &Parsed) -> Res<i32> {
    if !p.flag("json") {
        return Err(fail("sources is data only: give --json"));
    }
    let tree = tree::load(dir).map_err(fail)?;
    let s = tree.step(p.id()).ok_or_else(|| fail(TreeError::NoStep(p.id().to_string())))?;
    let listed = numtrail::sources(&s.obj).map_err(fail)?;
    println!("{}", serde_json::to_string(&listed).map_err(fail)?);
    Ok(0)
}

fn show(dir: &std::path::Path, p: &Parsed) -> Res<i32> {
    let tree = tree::load(dir).map_err(fail)?;
    let s = tree.step(p.id()).ok_or_else(|| fail(TreeError::NoStep(p.id().to_string())))?;
    let ctx = Ctx::load()?;
    let found = records(&ctx)?;
    let facts = step_facts(&ctx, dir, &tree, &found.jobs)?;
    let bad = unproven(&ctx, dir, &[s], &found)?;
    if p.flag("json") {
        found.warnings().iter().for_each(|w| eprintln!("job step: {w}"));
        println!("{}", with_facts(&tree, s, &facts, &bad));
        return Ok(0);
    }
    for (k, v) in &s.obj {
        match v {
            Value::String(t) => println!("{k}: {t}"),
            other => println!("{k}: {other}"),
        }
    }
    let by: Vec<&str> = tree.revised_by(s.id()).collect();
    if !by.is_empty() {
        println!("revised_by: {}", json!(by));
    }
    if let Some(f) = facts.get(s.id()) {
        if !f.counts().is_empty() {
            println!("jobs: {}", f.counts());
        }
        if let Some(t) = last_time(f)? {
            println!("last_activity: {t}");
        }
    }
    if let Some(why) = bad.get(s.id()) {
        println!("unproven: {}", why.join("; "));
    }
    found.warnings().iter().for_each(|w| println!("{w}"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_tree_and_a_folder_with_no_repository_name_no_commit() {
        let d = crate::core::testutil::scratch("step-commit-hint");
        std::fs::create_dir_all(d.join("plan")).unwrap();
        std::fs::write(d.join(tree::FILE), "a\n").unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&d).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).status().unwrap().success(), "{args:?}");
        git(&["init", "-q"]);
        assert_eq!(commit_hint(&d), Ok(None), "untracked");
        git(&["add", tree::FILE]);
        git(&["commit", "-qm", "tree"]);
        assert_eq!(commit_hint(&d), Ok(None), "clean");
        std::fs::write(d.join(tree::FILE), "b\n").unwrap();
        assert!(commit_hint(&d).unwrap().is_some(), "changed");
    }
}
