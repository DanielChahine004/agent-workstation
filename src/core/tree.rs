//! The decision tree of a project, `plan/tree.jsonl`: one step (a JSON object) a line. The rules are those of the page's
//! `trParse` (web/index.html) plus the fields `plan`, `decides`, `ok`, `wait`, `options`, `reply` and `after` (which the page
//! ignores); the error wording is the page's. Every write holds a lock on the `plan/` folder itself (no lock file is left), checks the whole file as it would be, and replaces it by rename.

use super::aside::{self, Aside, AsideDate};
use super::batch::{self, Rev};
use super::state::{create_dir_all, write_atomic, FileLock, Mode};
use super::tap_only::{self, By};
use super::when;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

pub const FILE: &str = "plan/tree.jsonl";
pub const STATES: [&str; 4] = ["kept", "dead", "open", "planned"];
/// The most characters of a user's answer.
pub const REPLY_MAX: usize = 500;

/// An answer a kept or dead step had before `job step set` changed it (`was`, oldest first). One of the two is there.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Was {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub found: Option<String>,
    /// The day it was replaced.
    pub until: AsideDate,
}

/// One answer of the user, kept on the step for good (`asked`, oldest first): clearing a `wait` or a `reply` leaves it.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    /// The `wait` it answered; none for a comment on a plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// The answer buttons the question had.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    pub text: String,
    pub at: String,
    pub by: By,
}

/// Put the step's `reply`, when it has one that `asked` does not hold yet, on `asked`. Called when an answer arrives, and again
/// before a clear, so that an answer recorded before there was an `asked` is kept too.
pub fn keep_asked(o: &mut Map<String, Value>) -> Result<(), TreeError> {
    let Some(reply) = o.get("reply") else { return Ok(()) };
    let string = |v: Option<&Value>| v.and_then(Value::as_str).map(String::from);
    let question = string(reply.get("to").or_else(|| o.get("wait")));
    let options = match o.get("options") {
        Some(v) if question.is_some() && question == string(o.get("wait")) => Some(Vec::<String>::deserialize(v).map_err(|e| TreeError::Invalid(format!("\"options\": {e}")))?),
        _ => None,
    };
    let (Some(text), Some(at)) = (string(reply.get("text")), string(reply.get("at"))) else { return Err(TreeError::Invalid("\"reply\" lacks its text or time".into())) };
    let by = if reply.get("via").and_then(Value::as_str) == Some("voice") { By::Voice } else { By::Tap };
    let new = Asked { question, options, text, at, by };
    let list = o.entry("asked").or_insert_with(|| Value::Array(vec![]));
    let list = list.as_array_mut().ok_or_else(|| TreeError::Invalid("\"asked\" is not a list".into()))?;
    let held = Vec::<Asked>::deserialize(&Value::Array(list.clone())).map_err(|e| TreeError::Invalid(format!("\"asked\": {e}")))?;
    if !held.iter().any(|a| (&a.question, &a.text, &a.at) == (&new.question, &new.text, &new.at)) {
        list.push(json!(new));
    }
    Ok(())
}

/// Before a step's `reply` is removed, keep its time in `replied_at`: a parked question of the loop stays answered by it
/// (`loops::web`).
pub fn keep_reply_time(o: &mut Map<String, Value>) {
    let Some(at) = o.get("reply").map(|r| r["at"].clone()) else { return };
    let list = o.entry("replied_at").or_insert_with(|| Value::Array(vec![]));
    list.as_array_mut().expect("a parsed step's replied_at is a list").push(at);
}

/// Before `new` is laid over a step `o`: a kept or dead step whose `result` or `found` changes keeps the old pair in `was`.
pub fn keep_old_answer(o: &mut Map<String, Value>, new: &Map<String, Value>) -> Result<(), TreeError> {
    let answered = matches!(o.get("state").and_then(Value::as_str), Some("kept" | "dead"));
    if !answered || !["result", "found"].iter().any(|k| new.get(*k).is_some_and(|v| o.get(*k) != Some(v))) {
        return Ok(());
    }
    let text = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
    let old = Was { result: text("result"), found: text("found"), until: aside::clock(when::now()).map_err(TreeError::Invalid)?.0 };
    let list = o.entry("was").or_insert_with(|| Value::Array(vec![]));
    list.as_array_mut().expect("a parsed step's was is a list").push(json!(old));
    Ok(())
}

#[derive(Debug)]
pub struct Step {
    /// Line number in the file, from 1.
    pub line: usize,
    pub obj: Map<String, Value>,
}

impl Step {
    /// A string field; None when the step has no such string.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.obj.get(key).and_then(Value::as_str)
    }

    pub fn id(&self) -> &str {
        self.text("id").expect("a parsed step has an id")
    }

    /// None for the root.
    pub fn parent(&self) -> Option<&str> {
        self.text("parent")
    }

    /// The step's `aside` record, when it has one.
    pub fn aside(&self) -> Option<Aside> {
        self.obj.get("aside").map(|v| aside::from_value(v).expect("a parsed step has a valid aside"))
    }

    /// The ids of the steps whose answer this one changed; empty when it names none.
    pub fn revises(&self) -> impl Iterator<Item = &str> {
        self.obj.get("revises").and_then(Value::as_array).into_iter().flatten().map(|v| v.as_str().expect("a parsed step's revises holds ids"))   // fallback: a step with no revises names none
    }

    /// Needs the user: a `wait` that no `reply` has answered.
    pub fn waiting(&self) -> bool {
        self.obj.contains_key("wait") && !self.obj.contains_key("reply")
    }

    /// The ids of the steps this one comes after; empty when it names none.
    pub fn after(&self) -> impl Iterator<Item = &str> {
        self.obj.get("after").and_then(Value::as_array).into_iter().flatten().map(|v| v.as_str().expect("a parsed step's after holds ids"))   // fallback: a step with no after names none
    }

    /// The user (or the loop's stand-in) approved this plan, and it has not run yet.
    pub fn approved(&self) -> bool {
        self.text("state") == Some("planned") && self.obj.contains_key("ok")
    }
}

#[derive(Debug)]
pub struct Tree {
    /// The steps in file order.
    pub steps: Vec<Step>,
}

impl Tree {
    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id() == id)
    }

    /// The ids of the steps that say they changed `id`'s answer, in file order.
    pub fn revised_by<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a str> {
        self.steps.iter().filter(move |s| s.revises().any(|r| r == id)).map(Step::id)
    }

    /// The steps `step` comes after that are not kept, in the order it names them; empty when it may start.
    pub fn held_by<'a>(&'a self, step: &'a Step) -> Vec<&'a Step> {
        step.after().map(|id| self.step(id).expect("a parsed tree has every after id")).filter(|s| s.text("state") != Some("kept")).collect()
    }
}

/// A string of 1 to `max` characters.
fn short_text(v: &Value, max: usize) -> bool {
    v.as_str().is_some_and(|s| !s.is_empty() && s.chars().count() <= max)
}

/// The shape of a step's time and of its `date`, each compiled once: the status reads every loop project's tree at each build,
/// and compiling a pattern (some 0.3 ms) for every field of every step made one build take over a second on long trees.
fn time_shape() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d(:\d\d(\.\d+)?)?(Z|[+-]\d\d:?\d\d)$").expect("fixed pattern"))
}

fn date_shape() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\d$").expect("fixed pattern"))
}

fn iso_time(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| time_shape().is_match(s) && s.parse::<jiff::Timestamp>().is_ok()) // fallback: a time that does not parse makes the step invalid, reported by line
}

/// The rules one line must satisfy on its own: every one it breaks, the field named in each; empty when it breaks none.
fn check(o: &Map<String, Value>) -> Vec<String> {
    let mut bad: Vec<String> = vec![];
    let chars = |v: &Value| v.as_str().map(|s| s.chars().count());
    // ` (it is N)` for a string that is too long; nothing for another fault
    let is = |v: &Value, max: usize| chars(v).filter(|n| *n > max).map(|n| format!(" (it is {n})")).unwrap_or_default(); // fallback: a value that is not an over-long string has no length to tell
    let planned = o.get("state").and_then(Value::as_str) == Some("planned");
    for k in ["id", "short", "title", "result"] {
        if k == "result" && planned && !o.contains_key(k) {
            continue;
        }
        if !o.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            bad.push(format!("\"{k}\" must be a non-empty string"));
        }
    }
    match o.get("parent") {
        Some(Value::Null) => {}
        Some(Value::String(p)) if !p.is_empty() => {}
        _ => bad.push("\"parent\" must be an id, or null for the root".into()),
    }
    if !o.get("state").and_then(Value::as_str).is_some_and(|s| STATES.contains(&s)) {
        let got = o.get("state").map(|v| format!(" (got {v})")).unwrap_or_default(); // fallback: a missing state has no value to show
        bad.push(format!("\"state\" must be kept, dead, open or planned{got}"));
    }
    for (k, max) in [("short", 28), ("title", 32), ("result", 32)] {
        if let Some(n) = o.get(k).and_then(Value::as_str).map(|s| s.chars().count()).filter(|n| *n > max) {
            bad.push(format!("\"{k}\" is {n} characters; at most {max}"));
        }
    }
    if o.contains_key("fig") {
        bad.push("\"fig\" is replaced by \"figs\": a list of {\"path\": ..., \"caption\": ...}".into());
    }
    if o.get("note").is_some_and(|v| !short_text(v, usize::MAX)) {
        bad.push("\"note\" must be a path".into());
    }
    if let Some(v) = o.get("question").filter(|v| !short_text(v, 80)) {
        bad.push(format!("\"question\" must be the step's question in at most 80 characters{}", is(v, 80)));
    }
    for (k, max) in [("tried", 160), ("found", 200), ("wait", 200)] {
        if let Some(v) = o.get(k).filter(|v| !short_text(v, max)) {
            bad.push(format!("\"{k}\" must be one sentence of at most {max} characters{}", is(v, max)));
        }
    }
    let fig_ok = |f: &Value| f.get("path").is_some_and(|p| short_text(p, usize::MAX)) && f.get("caption").and_then(Value::as_str).is_some_and(|c| c.chars().count() <= 140);
    if o.get("figs").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(fig_ok))) {
        let long: String = o["figs"].as_array().into_iter().flatten().enumerate().filter_map(|(i, f)| chars(f.get("caption")?).filter(|n| *n > 140).map(|n| format!(" (caption {} is {n})", i + 1))).collect(); // fallback: figs that are no list have no captions to count
        bad.push(format!("\"figs\" must be a list of {{\"path\": ..., \"caption\": ...}} with captions of at most 140 characters{long}"));
    }
    if o.get("runs").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|x| short_text(x, usize::MAX)))) {
        bad.push("\"runs\" must be a list of job ids".into());
    }
    for k in ["files", "commits"] {
        if o.get(k).is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|x| short_text(x, usize::MAX)))) {
            bad.push(format!("\"{k}\" must be a list of strings"));
        }
    }
    // a plain string is a reason written before reasons carried their time
    let note_ok = |n: &Value| short_text(n, 200) || (n.get("why").is_some_and(|w| short_text(w, 200)) && iso_time(n.get("at")));
    if o.get("run_notes").is_some_and(|v| !v.as_object().is_some_and(|m| m.values().all(note_ok))) {
        let long: String = o["run_notes"].as_object().into_iter().flatten().filter_map(|(id, n)| chars(n.get("why").unwrap_or(n)).filter(|l| *l > 200).map(|l| format!(" (the reason for {id} is {l})"))).collect(); // fallback: a plain string reason is its own text; notes that are no object have none to count
        bad.push(format!("\"run_notes\" must be {{job id: {{\"why\": at most 200 characters, \"at\": an ISO time}}}}{long}"));
    }
    if o.get("filed_by").is_some_and(|v| !short_text(v, usize::MAX)) {
        bad.push("\"filed_by\" must be a session id".into());
    }
    if o.get("written").is_some_and(|v| !iso_time(Some(v))) {
        bad.push("\"written\" must be an ISO time".into());
    }
    if o.get("after").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|x| short_text(x, usize::MAX)))) {
        bad.push("\"after\" must be a list of step ids".into());
    }
    if o.get("revises").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|x| short_text(x, usize::MAX)))) {
        bad.push("\"revises\" must be a list of step ids".into());
    }
    if o.get("replied_at").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|x| iso_time(Some(x))))) {
        bad.push("\"replied_at\" must be a list of ISO times".into());
    }
    match o.get("was").map(Vec::<Was>::deserialize) {
        Some(Err(e)) => bad.push(format!("\"was\": {e}")),
        Some(Ok(list)) if list.iter().any(|w| w.result.is_none() && w.found.is_none()) => bad.push("\"was\" holds an old answer with neither \"result\" nor \"found\"".into()),
        _ => {}
    }
    if let Some(Err(e)) = o.get("asked").map(Vec::<Asked>::deserialize) {
        bad.push(format!("\"asked\": {e}"));
    }
    if o.get("date").is_some_and(|v| !v.as_str().is_some_and(|d| date_shape().is_match(d))) {
        bad.push("\"date\" must be YYYY-MM-DD".into());
    }
    for (k, max) in [("plan", 160), ("decides", 120)] {
        match o.get(k) {
            Some(_) if !planned => bad.push(format!("\"{k}\" is only for a planned step")),
            Some(v) if short_text(v, max) => {}
            None if !planned => {}
            v => bad.push(format!("\"{k}\" must be one sentence of at most {max} characters on a planned step{}", v.map(|v| is(v, max)).unwrap_or_default())), // fallback: a missing field has no length
        }
    }
    if o.get("ok").is_some_and(|v| !iso_time(v.get("at"))) {
        bad.push("\"ok\" must be {\"at\": an ISO time}".into());
    }
    if let Some(v) = o.get("options") {
        if !o.contains_key("wait") {
            bad.push("\"options\" needs \"wait\"".into());
        }
        if !v.as_array().is_some_and(|a| (1..=3).contains(&a.len()) && a.iter().all(|x| short_text(x, 24))) {
            let long: String = v.as_array().into_iter().flatten().enumerate().filter_map(|(i, x)| chars(x).filter(|n| *n > 24).map(|n| format!(" (option {} is {n})", i + 1))).collect(); // fallback: options that are no list have none to count
            let many = v.as_array().filter(|a| a.len() > 3).map(|a| format!(" (there are {})", a.len())).unwrap_or_default(); // fallback: the count is told only when it is the fault
            bad.push(format!("\"options\" must be a list of 1 to 3 strings of at most 24 characters{many}{long}"));
        }
    }
    if o.get("reply").is_some_and(|v| !(v.get("text").is_some_and(|t| short_text(t, REPLY_MAX)) && iso_time(v.get("at")))) {
        let n = o["reply"].get("text").map(|t| is(t, REPLY_MAX)).unwrap_or_default(); // fallback: a reply with no text has no length
        bad.push(format!("\"reply\" must be {{\"text\": at most {REPLY_MAX} characters, \"at\": an ISO time}}{n}"));
    }
    if let Some(Err(e)) = o.get("aside").map(aside::from_value) {
        bad.push(e);
    }
    bad
}

/// Every rule the step `o`, about to be written into `tree` (`adding`: as a new line), breaks by itself or by what it names.
/// With no tree yet, what it names is left to `parse`.
pub fn violations(tree: Option<&Tree>, o: &Map<String, Value>, adding: bool) -> Vec<String> {
    let mut bad = check(o);
    let Some(tree) = tree else { return bad };
    let id = o.get("id").and_then(Value::as_str);
    let known = |x: &str| tree.step(x).is_some() || id == Some(x);
    if let Some(first) = id.filter(|_| adding).and_then(|id| tree.step(id)) {
        bad.push(format!("id \"{}\" is already used on line {}", first.id(), first.line));
    }
    if let Some(p) = o.get("parent").and_then(Value::as_str).filter(|p| !p.is_empty() && !known(p)) {
        bad.push(format!("parent \"{p}\" is not an id in the file"));
    }
    for k in ["after", "revises"] {
        for x in o.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|x| !x.is_empty() && !known(x)) { // fallback: a list of the wrong shape is told by `check`
            bad.push(format!("{k} \"{x}\" is not an id in the file"));
        }
    }
    bad
}

/// Does this step ask something of the user: a `wait`, or a plan with no `ok`, until a `reply`.
pub fn asks_user(o: &Map<String, Value>) -> bool {
    let has = |k: &str| o.get(k).is_some_and(|v| !v.is_null());
    !has("reply") && (has("wait") || (o.get("state").and_then(Value::as_str) == Some("planned") && !has("ok")))
}

/// The tree of a file's text, else `plan/tree.jsonl line N: what is wrong`.
pub fn parse(text: &str) -> Result<Tree, String> {
    let bad = |n: usize, m: String| format!("{FILE} line {n}: {m}");
    let mut steps: Vec<Step> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    for (i, raw) in text.split('\n').enumerate() {
        let n = i + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(raw).map_err(|_| bad(n, "not valid JSON".into()))?;
        let Value::Object(obj) = v else { return Err(bad(n, "not a JSON object".into())) };
        if let Some(m) = check(&obj).into_iter().next() {
            return Err(bad(n, m));
        }
        let step = Step { line: n, obj };
        if let Some(&first) = at.get(step.id()) {
            return Err(bad(n, format!("id \"{}\" is already used on line {}", step.id(), steps[first].line)));
        }
        at.insert(step.id().to_string(), steps.len());
        steps.push(step);
    }
    if steps.is_empty() {
        return Err(format!("{FILE} is empty: it needs one root line"));
    }
    let roots: Vec<&Step> = steps.iter().filter(|s| s.parent().is_none()).collect();
    let Some(root) = roots.first() else { return Err(format!("{FILE} has no root: one line needs \"parent\": null")) };
    if let Some(second) = roots.get(1) {
        return Err(bad(second.line, format!("a second root (line {} is the root already)", root.line)));
    }
    let mut kids: HashMap<&str, Vec<&str>> = HashMap::new();
    for s in &steps {
        if let Some(p) = s.parent() {
            if !at.contains_key(p) {
                return Err(bad(s.line, format!("parent \"{p}\" is not an id in the file")));
            }
            kids.entry(p).or_default().push(s.id());
        }
    }
    let mut seen = HashSet::new();
    let mut walk = vec![root.id()];
    while let Some(id) = walk.pop() {
        seen.insert(id);
        if let Some(k) = kids.get(id) {
            walk.extend(k);
        }
    }
    if let Some(lost) = steps.iter().find(|s| !seen.contains(s.id())) {
        return Err(bad(lost.line, format!("\"{}\" is in a cycle and never reaches the root", lost.id())));
    }
    for s in &steps {
        if let Some(a) = s.after().find(|a| !at.contains_key(*a)) {
            return Err(bad(s.line, format!("after \"{a}\" is not an id in the file")));
        }
        if let Some(r) = s.revises().find(|r| !at.contains_key(*r)) {
            return Err(bad(s.line, format!("revises \"{r}\" is not an id in the file")));
        }
        if s.revises().any(|r| r == s.id()) {
            return Err(bad(s.line, format!("\"{}\" cannot revise itself", s.id())));
        }
    }
    let mut done = HashSet::new();
    for i in 0..steps.len() {
        if let Some(cycle) = after_cycle(&steps, &at, i, &mut vec![], &mut done) {
            return Err(bad(steps[at[cycle[0]]].line, format!("after: cycle {}", cycle.join(" -> "))));
        }
    }
    Ok(Tree { steps })
}

/// A cycle of `after` reachable from step `i`, as ids that begin and end with the same one. `path` holds the steps being walked,
/// `done` those that reach no cycle.
fn after_cycle<'a>(steps: &'a [Step], at: &HashMap<String, usize>, i: usize, path: &mut Vec<&'a str>, done: &mut HashSet<usize>) -> Option<Vec<&'a str>> {
    let id = steps[i].id();
    if let Some(from) = path.iter().position(|p| *p == id) {
        let mut cycle = path[from..].to_vec();
        cycle.push(id);
        return Some(cycle);
    }
    if done.contains(&i) {
        return None;
    }
    path.push(id);
    let found = steps[i].after().find_map(|a| after_cycle(steps, at, at[a], path, done));
    path.pop();
    done.insert(i);
    found
}

#[derive(Debug)]
pub enum TreeError {
    /// The project has no tree file.
    NoFile,
    /// No step with this id.
    NoStep(String),
    /// The file, or the file as it would be after the change, breaks a rule.
    Invalid(String),
    /// The change is not allowed; the file is untouched.
    Refused(String),
    Io(super::Error),
}

impl std::fmt::Display for TreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeError::NoFile => write!(f, "there is no {FILE}"),
            TreeError::NoStep(id) => write!(f, "no step \"{id}\" in {FILE}"),
            TreeError::Invalid(m) | TreeError::Refused(m) => f.write_str(m),
            TreeError::Io(e) => e.fmt(f),
        }
    }
}

/// The file's text in project folder `dir`; None when there is no file.
fn read_text(dir: &Path) -> Result<Option<String>, TreeError> {
    let path = dir.join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::Io(super::Error::io("read", &path, e))),
    }
}

/// The tree of the project folder `dir`.
pub fn load(dir: &Path) -> Result<Tree, TreeError> {
    let text = read_text(dir)?.ok_or(TreeError::NoFile)?;
    parse(&text).map_err(TreeError::Invalid)
}

/// Whether a change is written or only checked and shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Save {
    Write,
    /// Nothing is made or changed on disk, the `plan/` folder included.
    DryRun,
}

/// Read, change and write under the lock. `change` gets the valid tree (None: no file yet) and returns the step's line (0 with
/// `add`) and new object; the step on that line is replaced, or with `add` appended. Nothing is written unless the whole file is
/// valid afterwards. Returns the step's line as written.
fn write(dir: &Path, add: bool, save: Save, change: impl FnOnce(Option<&Tree>) -> Result<(usize, Map<String, Value>), TreeError>) -> Result<String, TreeError> {
    let path = dir.join(FILE);
    let plan = path.parent().expect("the file is in plan/");
    if !add && read_text(dir)?.is_none() {
        return Err(TreeError::NoFile); // no lock file is left in a project with no tree
    }
    let _lock = match save {
        Save::Write => {
            if add {
                create_dir_all(plan).map_err(TreeError::Io)?;
            }
            Some(FileLock::acquire_dir(plan).map_err(TreeError::Io)?) // the plan/ folder itself: no lock file to commit
        }
        Save::DryRun => None,
    };
    let text = read_text(dir)?;
    let tree = match &text {
        Some(t) => Some(parse(t).map_err(TreeError::Invalid)?),
        None => None,
    };
    let (line, mut obj) = change(tree.as_ref())?;
    obj.insert("written".into(), json!(now_iso()?)); // the step's own last write, one of its facts
    let text = text.unwrap_or_default(); // fallback: a new file starts from empty text
    let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
    let new = Value::Object(obj).to_string();
    let at = if add {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.push(new);
        lines.push(String::new());
        lines.len() - 2
    } else {
        lines[line - 1] = new;
        line - 1
    };
    settle_asides(&mut lines)?;
    let out = lines.join("\n");
    parse(&out).map_err(TreeError::Invalid)?;
    if save == Save::Write {
        write_atomic(&path, out.as_bytes(), Mode::Default).map_err(TreeError::Io)?;
    }
    Ok(lines.swap_remove(at))
}

/// A date that has come is written as `back` on the next write of the file (readers treat it as back before that).
fn settle_asides(lines: &mut [String]) -> Result<(), TreeError> {
    let (today, _) = aside::clock(when::now()).map_err(TreeError::Invalid)?;
    for raw in lines.iter_mut() {
        if !raw.contains("\"aside\"") {
            continue;
        }
        let Ok(Value::Object(mut o)) = serde_json::from_str(raw) else { continue }; // fallback: a line that is not an object fails the whole-file check that follows
        let Some(mut a) = o.get("aside").and_then(|v| aside::from_value(v).ok()) else { continue }; // fallback: a bad record fails the whole-file check that follows
        if a.settle(today) {
            o.insert("aside".into(), json!(a));
            *raw = Value::Object(o).to_string();
        }
    }
    Ok(())
}

/// Put a step aside, say who watches for its event, or bring it back; `now` is unix time.
pub fn set_aside(dir: &Path, id: &str, change: aside::Change, now: f64) -> Result<Aside, TreeError> {
    set_aside_as(dir, id, change, now, Save::Write).map(|(aside, _)| aside)
}

/// `set_aside`, or with `Save::DryRun` its check alone; also the step's line.
pub fn set_aside_as(dir: &Path, id: &str, change: aside::Change, now: f64, save: Save) -> Result<(Aside, String), TreeError> {
    let (today, at) = aside::clock(now).map_err(TreeError::Invalid)?;
    let mut out = None;
    let line = update_as(dir, id, save, |_, o| {
        if matches!(change, aside::Change::Put(..)) && !asks_user(o) {
            return Err(TreeError::Refused(format!("step \"{id}\" asks nothing of the user: there is nothing to put aside")));
        }
        let old = o.get("aside").map(aside::from_value).transpose().map_err(TreeError::Invalid)?;
        let new = aside::apply(old.as_ref(), change, today, &at).map_err(TreeError::Refused)?;
        o.insert("aside".into(), json!(new));
        out = Some(new);
        Ok(())
    })?;
    Ok((out.expect("an update that succeeded ran its change"), line))
}

/// Append a step (the file and `plan/` are made for the first one).
pub fn add(dir: &Path, obj: Map<String, Value>) -> Result<(), TreeError> {
    add_as(dir, Save::Write, |_| Ok(obj)).map(drop)
}

/// `add` of the step `make` returns for the tree as it is (None: no file yet); returns its line.
pub fn add_as(dir: &Path, save: Save, make: impl FnOnce(Option<&Tree>) -> Result<Map<String, Value>, TreeError>) -> Result<String, TreeError> {
    write(dir, true, save, |tree| Ok((0, make(tree)?)))
}

/// Change one step's object in place.
pub fn update(dir: &Path, id: &str, change: impl FnOnce(&mut Map<String, Value>) -> Result<(), TreeError>) -> Result<(), TreeError> {
    update_as(dir, id, Save::Write, |_, o| change(o)).map(drop)
}

/// `update`, or with `Save::DryRun` its check alone; `change` also sees the tree. Returns the step's line.
pub fn update_as(dir: &Path, id: &str, save: Save, change: impl FnOnce(&Tree, &mut Map<String, Value>) -> Result<(), TreeError>) -> Result<String, TreeError> {
    write(dir, false, save, |tree| {
        let tree = tree.ok_or(TreeError::NoFile)?;
        let step = tree.step(id).ok_or_else(|| TreeError::NoStep(id.to_string()))?;
        let mut obj = step.obj.clone();
        change(tree, &mut obj)?;
        Ok((step.line, obj))
    })
}

pub(crate) fn now_iso() -> Result<String, TreeError> {
    when::format_in(when::now(), &when::local_zone(), "%Y-%m-%dT%H:%M:%S%:z").map_err(TreeError::Io)
}

/// Who approves, and what they saw.
enum Approve<'a> {
    /// The user's tap on one step; `seen` when the tap came from a row that drew it.
    Tap { seen: Option<&'a Rev> },
    /// The user's one tap for several in-repo plans.
    Batch { seen: &'a Rev },
    /// `judged` is the step as the stand-in read it.
    StandIn { judged: &'a Map<String, Value> },
}

/// The label a step is named by wherever the user reads it: its question, else its short label, else its title.
pub fn label(step: &serde_json::Map<String, Value>) -> Option<&str> {
    ["question", "short", "title"].iter().find_map(|k| step.get(*k).and_then(Value::as_str))
}

/// The user's Approve tap: `ok` on a planned step. Only the page's route calls this.
pub fn approve(dir: &Path, id: &str, by: By) -> Result<(), TreeError> {
    set_ok(dir, id, Approve::Tap { seen: None }, by)
}

/// The Approve tap on a row of "Waiting on you": refused when the step differs from the one the row drew.
pub fn approve_seen(dir: &Path, id: &str, seen: &Rev, by: By) -> Result<(), TreeError> {
    set_ok(dir, id, Approve::Tap { seen: Some(seen) }, by)
}

/// One step of the batch tap: the same `ok`, marked `batch`, only on a step that is still as drawn and may be batched.
pub fn approve_batch(dir: &Path, id: &str, seen: &Rev, by: By) -> Result<(), TreeError> {
    set_ok(dir, id, Approve::Batch { seen }, by)
}

/// The loop's stand-in approves (`job loop approve`): the same `ok`, marked `by`, which the user's tap never carries.
/// `judged` is the step as the stand-in read it: one that differs now is not approved.
pub fn approve_by_standin(dir: &Path, id: &str, judged: &Map<String, Value>) -> Result<(), TreeError> {
    set_ok(dir, id, Approve::StandIn { judged }, By::Tap)
}

fn set_ok(dir: &Path, id: &str, how: Approve, by: By) -> Result<(), TreeError> {
    update(dir, id, |o| {
        if o.get("state").and_then(Value::as_str) != Some("planned") {
            return Err(TreeError::Refused(format!("step \"{id}\" is not planned: there is nothing to approve")));
        }
        let changed = || {
            TreeError::Refused(match by {
                By::Voice => format!("step \"{id}\" is not approved: the plan changed and must be read again (voice approves only the version it read back, its \"rev\")"),
                By::Tap => format!("step \"{id}\" changed since it was shown: it is not approved"),
            })
        };
        let mut ok = json!({"at": now_iso()?});
        match how {
            Approve::Tap { seen } => {
                if seen.is_some_and(|r| *r != batch::rev(o)) {
                    return Err(changed());
                }
            }
            Approve::Batch { seen } => {
                if *seen != batch::rev(o) {
                    return Err(changed());
                }
                if let Some(why) = batch::why_not(o) {
                    return Err(TreeError::Refused(format!("step \"{id}\" {why}")));
                }
                ok["batch"] = json!(true);
            }
            Approve::StandIn { judged } => {
                if o != judged {
                    return Err(TreeError::Refused(format!("step \"{id}\" changed while it was judged: it is not approved")));
                }
                ok["by"] = json!("stand-in");
            }
        }
        if by == By::Voice {
            ok["via"] = json!("voice");
        }
        o.insert("ok".into(), ok);
        o.shift_remove("aside"); // it is answered
        Ok(())
    })
}

/// The user's answer: `reply` on a step with a `wait`, or their comment on a plan they have not approved (it approves nothing). Only the answer route calls this. An answer by voice is refused when the
/// step or the answer names something only a tap may do (`tap_only`) and `voice_needs_tap` is set; it is judged on the step as it
/// is written, under the lock. A reply by voice says so (`via`), and one on such a step is marked `cannot_be_undone`.
pub fn answer(dir: &Path, id: &str, text: &str, by: By, voice_needs_tap: bool) -> Result<(), TreeError> {
    update(dir, id, |o| {
        let open_plan = o.get("state").and_then(Value::as_str) == Some("planned") && !o.contains_key("ok");
        if !o.contains_key("wait") && !open_plan {
            return Err(TreeError::Refused(format!("step \"{id}\" asks nothing: it has no \"wait\"")));
        }
        let mut shown: Vec<&str> = ["title", "short", "question", "wait"].iter().filter_map(|k| o.get(*k).and_then(Value::as_str)).collect();
        shown.extend(o.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)); // fallback: a step with no options has no labels to check
        shown.push(text);
        let cannot_be_undone = by == By::Voice && tap_only::needs_tap(&shown);
        if cannot_be_undone && voice_needs_tap {
            return Err(TreeError::Refused(format!("step \"{id}\" needs a tap in the app: it names something hard to undo, so voice may not answer it")));
        }
        let mut reply = json!({"text": text, "at": now_iso()?});
        if let Some(question) = o.get("wait") {
            reply["to"] = question.clone(); // an answer, not a comment on a plan: it stays one if the question is cleared
        }
        if by == By::Voice {
            reply["via"] = json!("voice");
        }
        if cannot_be_undone {
            reply["cannot_be_undone"] = json!(true);
        }
        o.insert("reply".into(), reply);
        keep_asked(o)?;
        o.shift_remove("aside"); // it is answered
        Ok(())
    })
}
