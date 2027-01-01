//! The server's record on each review file, in the state folder (`reviews/<name>.json`), never in a repo: the user's decisions, the
//! go, and the outcomes the acting agent writes back. What counts is worked out against the review file at every read: a decision
//! counts only while its item's hash is unchanged (and, for an item that moves the branch, while `head` is), and a go stands only
//! while what it recorded is still what the file and the decisions say.

use super::{parse, refuse, Commit, Item, ItemHash, ItemId, Kind, Outside, Review, ReviewError, SUFFIX};
use crate::core::state::{write_atomic, FileLock, Mode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the user decided on one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Send it, with the text as approved (for a `to_user` item: the user's own reply).
    Approve,
    /// Send it back with a note; the go is refused while one item is sent back.
    Change,
    /// A `to_user` item that gets no reply.
    NoReply,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub action: Action,
    /// The text as approved; empty means nothing is posted for this item. None where the item has no text.
    pub text: Option<String>,
    pub note: Option<String>,
    pub t: f64,
    /// The item as it was shown.
    pub hash: ItemHash,
    /// The commit a push would have sent when the user decided.
    pub head: Commit,
}

/// Why a recorded decision no longer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reopened {
    ItemChanged,
    HeadChanged,
}

/// One item of the list the go recorded: what would leave the PC for it, and the exact text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoItem {
    pub id: ItemId,
    pub outside: Vec<Outside>,
    /// The text as it is posted: the approved text, then the item's footer. None when nothing is posted.
    pub text: Option<String>,
    pub hash: ItemHash,
}

/// How one action ended, written once by the agent that acted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done { link: String, t: f64 },
    Failed { reason: String, t: f64 },
}

/// One action of a go, in the order they run: the branch first and once, then each item's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoAction {
    pub action: Outside,
    /// None for the push, which is the file's.
    pub item: Option<ItemId>,
    pub text: Option<String>,
    pub url: Option<String>,
    pub outcome: Option<Outcome>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Go {
    pub t: f64,
    pub base: Commit,
    pub head: Commit,
    pub branch: String,
    /// The hash of the file but for its items.
    pub frame: String,
    pub items: Vec<GoItem>,
    /// The hash of all of the above, which the page sent back with the tap.
    pub shown: String,
    pub actions: Vec<GoAction>,
    /// The time of the second tap a force push needs.
    pub force_confirmed: Option<f64>,
    /// Why the go is void, written the first time the file or a decision is seen to differ from it: restoring them does not bring it back.
    pub void: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GoState {
    /// The list holds a force push and the second tap has not come.
    NeedsForce,
    /// The agent may act.
    Ready,
    /// Some actions have an outcome, none failed.
    Acting,
    Done,
    Failed,
    /// What it recorded changed before anything was done.
    Void,
}

impl GoState {
    pub fn name(self) -> &'static str {
        match self {
            GoState::NeedsForce => "needs_force",
            GoState::Ready => "ready",
            GoState::Acting => "acting",
            GoState::Done => "done",
            GoState::Failed => "failed",
            GoState::Void => "void",
        }
    }
}

impl Go {
    fn has_force(&self) -> bool {
        self.actions.iter().any(|a| a.action == Outside::ForcePush && a.outcome.is_none())
    }

    /// `changed`: what differs now from what the go recorded, if anything does.
    fn state(&self, changed: bool) -> GoState {
        let outcomes = self.actions.iter().filter(|a| a.outcome.is_some()).count();
        if self.actions.iter().any(|a| matches!(a.outcome, Some(Outcome::Failed { .. }))) {
            GoState::Failed
        } else if outcomes == self.actions.len() && outcomes > 0 {
            GoState::Done
        } else if changed {
            GoState::Void
        } else if outcomes > 0 {
            GoState::Acting
        } else if self.has_force() && self.force_confirmed.is_none() {
            GoState::NeedsForce
        } else if self.actions.is_empty() {
            GoState::Done // nothing leaves the PC: there is nothing to act on
        } else {
            GoState::Ready
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u64,
    decisions: BTreeMap<ItemId, Decision>,
    go: Option<Go>,
    /// Earlier goes, replaced by a new one: kept for their outcomes.
    past: Vec<Go>,
}

/// The decision on `item` that counts now, or why the recorded one does not.
fn counting<'a>(item: &Item, head: &Commit, d: Option<&'a Decision>) -> Result<Option<&'a Decision>, Reopened> {
    let Some(d) = d else { return Ok(None) };
    if d.hash != item.hash {
        return Err(Reopened::ItemChanged);
    }
    if item.common.outside.iter().any(|a| a.moves_branch()) && d.head != *head {
        return Err(Reopened::HeadChanged);
    }
    Ok(Some(d))
}

/// What the go would record now, or every reason it is refused.
struct Plan {
    items: Vec<GoItem>,
    actions: Vec<GoAction>,
    shown: String,
}

fn shown_hash(r: &Review, items: &[GoItem]) -> String {
    let v = json!({"base": r.base, "head": r.head, "branch": r.branch, "frame": r.frame, "items": items});
    crate::gocard::sha256::hex(super::canonical(&v).as_bytes())
}

fn plan(r: &Review, rec: &Record) -> Result<Plan, Vec<String>> {
    let mut blocked = vec![];
    if r.example {
        blocked.push("this file is an example, which can never be sent".to_string());
    }
    if r.checks.is_empty() {
        blocked.push("the file names no `checks` that passed on its head".to_string());
    }
    let mut items = vec![];
    for it in &r.items {
        let id = &it.common.id;
        match counting(it, &r.head, rec.decisions.get(id)) {
            Ok(Some(d)) if d.action == Action::Change => blocked.push(format!("item `{}` is sent back for a change", id.0)),
            Ok(Some(d)) => {
                // fallback: a decision without a text (no reply, or an item with none) posts nothing, like an empty text
                let text = d.text.as_deref().filter(|t| !t.trim().is_empty() && d.action == Action::Approve);
                let outside: Vec<Outside> = it.common.outside.iter().copied().filter(|a| a.moves_branch() || text.is_some()).collect();
                let posts = outside.iter().any(|a| a.sends_text());
                let text = text.filter(|_| posts).map(|t| match &it.common.footer {
                    Some(f) => format!("{t}\n\n{f}"),
                    None => t.to_string(),
                });
                items.push(GoItem { id: id.clone(), outside, text, hash: it.hash.clone() });
            }
            Ok(None) => blocked.push(format!("item `{}` is not decided", id.0)),
            Err(Reopened::ItemChanged) => blocked.push(format!("item `{}` changed since it was decided", id.0)),
            Err(Reopened::HeadChanged) => blocked.push(format!("item `{}` is to be decided again: the commit to push changed", id.0)),
        }
    }
    let posts = |i: &GoItem| i.outside.iter().any(|a| a.sends_text());
    if r.pr.is_none() && items.iter().any(posts) && !items.iter().any(|i| i.outside.contains(&Outside::OpenDraftPr)) {
        blocked.push("the item that opens the pull request sends no text, so the other texts have no pull request to go to".to_string());
    }
    if !blocked.is_empty() {
        return Err(blocked);
    }
    let mut actions = vec![];
    if let Some(a) = items.iter().flat_map(|i| &i.outside).copied().find(|a| a.moves_branch()) {
        actions.push(GoAction { action: a, item: None, text: None, url: None, outcome: None });
    }
    for (gi, it) in items.iter().zip(&r.items) {
        for a in gi.outside.iter().copied().filter(|a| a.sends_text()) {
            let url = if a == Outside::PostReply { it.common.url.clone() } else { None };
            actions.push(GoAction { action: a, item: Some(gi.id.clone()), text: gi.text.clone(), url, outcome: None });
        }
    }
    // the branch first, then the pull request the texts go to, then the texts in the file's order
    actions.sort_by_key(|a| match a.action {
        Outside::Push | Outside::ForcePush => 0,
        Outside::OpenDraftPr => 1,
        Outside::PostReply | Outside::PostComment | Outside::EditDescription => 2,
    });
    // An action already done under an earlier go (the same text to the same place, the same commits to the same branch) is
    // not done again: it keeps its outcome.
    for a in &mut actions {
        let same_branch = |g: &&Go| !a.action.moves_branch() || (g.head == r.head && g.base == r.base && g.branch == r.branch);
        let done = rec.go.iter().chain(&rec.past).filter(same_branch).flat_map(|g| &g.actions).find(|o| {
            o.action == a.action && o.item == a.item && o.text == a.text && o.url == a.url && matches!(o.outcome, Some(Outcome::Done { .. }))
        });
        if let Some(o) = done {
            a.outcome = o.outcome.clone();
        }
    }
    let shown = shown_hash(r, &items);
    Ok(Plan { items, actions, shown })
}

/// What differs between the go and what the file and the decisions say now; None while the go stands.
fn changed(r: &Review, rec: &Record, go: &Go) -> Option<String> {
    if let Some(why) = &go.void {
        return Some(why.clone());
    }
    if go.head != r.head {
        return Some(format!("the commit to push is now {}, and the go was for {}", r.head.0, go.head.0));
    }
    if go.base != r.base {
        return Some(format!("the base is now {}, and the go was for {}", r.base.0, go.base.0));
    }
    if go.branch != r.branch {
        return Some(format!("the branch is now {}, and the go was for {}", r.branch, go.branch));
    }
    match plan(r, rec) {
        Err(blocked) => Some(blocked.join("; ")),
        Ok(p) => {
            if let Some((now, _)) = p.items.iter().zip(&go.items).find(|(a, b)| a != b) {
                return Some(format!("item `{}` or its decision changed after the go", now.id.0));
            }
            (p.shown != go.shown).then(|| "the file changed after the go".to_string())
        }
    }
}

/// Write into the go that it is void, the first time the file or the decisions are seen to differ from it. True when it wrote.
fn settle(r: &Review, rec: &mut Record) -> bool {
    let Some(g) = &rec.go else { return false };
    if g.void.is_some() {
        return false;
    }
    let Some(why) = changed(r, rec, g) else { return false };
    rec.go.as_mut().expect("checked above").void = Some(why);
    true
}

/// The line the last screen shows for an action.
fn line(r: &Review, a: &GoAction) -> String {
    match a.action {
        Outside::Push => format!("Push {} to {} on {}, adding commits only", r.base.0, r.head.0, r.branch),
        Outside::ForcePush => format!("REPLACE the branch {}: {} and its history are overwritten by {}", r.branch, r.base.0, r.head.0),
        Outside::PostReply => format!("Post the text as a reply to the comment at {}", a.url.as_deref().expect("a checked file gives post_reply its url")),
        Outside::PostComment => "Post the text as a comment on the pull request".to_string(),
        Outside::EditDescription => "Replace the whole description with the text".to_string(),
        Outside::OpenDraftPr => format!("Open a draft pull request from {}, with the title \"{}\" and the text", r.branch, r.title),
    }
}

fn actions_json(acts: &[GoAction], r: Option<&Review>) -> Value {
    acts.iter()
        .enumerate()
        .map(|(i, a)| {
            let mut v = json!({"n": i + 1, "action": a.action, "item": a.item, "text": a.text, "url": a.url, "outcome": a.outcome});
            if let Some(r) = r {
                v["line"] = json!(line(r, a));
            }
            v
        })
        .collect()
}

fn go_json(go: &Go, changed: Option<&str>) -> Value {
    json!({
        "state": go.state(changed.is_some()).name(), "changed": changed, "t": go.t, "base": go.base, "head": go.head, "branch": go.branch,
        "items": go.items, "shown": go.shown, "actions": actions_json(&go.actions, None), "force_confirmed": go.force_confirmed,
    })
}

/// A review file as it stands: checked, or refused with the reason.
pub struct Listed {
    pub name: String,
    pub review: Result<Review, String>,
}

pub struct Store {
    /// The folder of the review files (config key `review_dir`).
    dir: Option<PathBuf>,
    /// The state folder's `reviews/`.
    own: PathBuf,
}

impl Store {
    pub fn of(ctx: &crate::cli::ctx::Ctx) -> Store {
        Store { dir: ctx.cfg.review_dir.clone(), own: ctx.state.dir().join("reviews") }
    }

    pub fn configured(&self) -> bool {
        self.dir.is_some()
    }

    fn folder(&self) -> Result<&Path, ReviewError> {
        self.dir.as_deref().ok_or_else(|| ReviewError::new(404, "no review folder is configured: set `review_dir` (JOB_REVIEW_DIR) to the folder the review files are written to"))
    }

    /// The folder of the records and the lock on it, held while a record is read to be changed.
    fn lock(&self) -> Result<FileLock, ReviewError> {
        std::fs::create_dir_all(&self.own).map_err(|e| ReviewError::new(500, format!("cannot make {}: {e}", self.own.display())))?;
        FileLock::acquire(&self.own.join(".lock")).map_err(|e| ReviewError::new(500, e.to_string()))
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.own.join(format!("{name}.json"))
    }

    fn record(&self, name: &str) -> Result<Record, ReviewError> {
        let p = self.record_path(name);
        let t = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Record { format: super::FORMAT, ..Record::default() }),
            Err(e) => return refuse(500, format!("cannot read {}: {e}", p.display())),
        };
        serde_json::from_str(&t).map_err(|e| ReviewError::new(500, format!("{} is not a review record: {e}", p.display())))
    }

    fn save(&self, name: &str, rec: &Record) -> Result<(), ReviewError> {
        let t = serde_json::to_string_pretty(rec).expect("a record serialises");
        write_atomic(&self.record_path(name), t.as_bytes(), Mode::Secret).map_err(|e| ReviewError::new(500, e.to_string()))
    }

    /// Read and check one file of the folder. 404 without the folder or the file; 422 with the reason when the file is refused.
    pub fn review(&self, name: &str) -> Result<Review, ReviewError> {
        if !super::name_ok(name) {
            return refuse(404, format!("no review file is named {name}"));
        }
        read_file(self.folder()?, name)?.map_err(|why| ReviewError::new(422, why))
    }

    /// Every `*.review.json` of the folder, by name.
    pub fn files(&self) -> Result<Vec<Listed>, ReviewError> {
        let dir = self.folder()?;
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) => return refuse(500, format!("cannot list the review folder {}: {e}", dir.display())),
        };
        let mut names = vec![];
        for e in rd {
            let e = e.map_err(|e| ReviewError::new(500, format!("cannot list the review folder {}: {e}", dir.display())))?;
            if let Some(n) = e.file_name().to_str().and_then(|n| n.strip_suffix(SUFFIX)) {
                names.push(n.to_string());
            }
        }
        names.sort();
        let mut out = vec![];
        for name in names {
            let review = if super::name_ok(&name) {
                match read_file(dir, &name) {
                    Ok(r) => r,
                    Err(e) if e.code == 404 => continue, // fallback: a file removed since the listing is no longer a review
                    Err(e) => return Err(e),
                }
            } else {
                Err(format!("the name before `{SUFFIX}` must be 1 to 200 letters, digits, `.`, `_` or `-`"))
            };
            out.push(Listed { name, review });
        }
        Ok(out)
    }

    /// `GET /api/reviews`: each file with its state, or the reason it is refused.
    pub fn list(&self) -> Result<Value, ReviewError> {
        if !self.configured() {
            return Ok(json!({"configured": false, "files": []}));
        }
        let mut rows = vec![];
        for f in self.files()? {
            rows.push(match &f.review {
                Err(why) => json!({"name": f.name, "ok": false, "refused": why}),
                Ok(r) => {
                    let rec = self.record(&f.name)?;
                    let counted: Vec<&Decision> = r.items.iter().filter_map(|i| counting(i, &r.head, rec.decisions.get(&i.common.id)).ok().flatten()).collect(); // fallback: a reopened item is not decided
                    let go = match &rec.go {
                        Some(g) => g.state(changed(r, &rec, g).is_some()).name(),
                        None => "none", // fallback: a review with no go recorded reads as the state none
                    };
                    json!({
                        "name": f.name, "ok": true, "id": r.id, "example": r.example, "title": r.title, "repo": r.repo, "pr": r.pr, "items": r.items.len(),
                        "decided": counted.len(), "sent_back": counted.iter().filter(|d| d.action == Action::Change).count(), "go": go,
                    })
                }
            });
        }
        Ok(json!({"configured": true, "files": rows}))
    }

    fn view_of(&self, r: &Review, rec: &Record) -> Value {
        let items: Vec<Value> = r
            .items
            .iter()
            .map(|it| {
                let stored = rec.decisions.get(&it.common.id);
                let mut v = Value::Object(it.raw.clone());
                v["hash"] = json!(it.hash);
                let shape = |d: &Decision| json!({"action": d.action, "text": d.text, "note": d.note, "t": d.t});
                match counting(it, &r.head, stored) {
                    Ok(d) => {
                        v["decision"] = d.map(shape).into();
                        v["reopened"] = Value::Null;
                        v["former"] = Value::Null;
                    }
                    Err(why) => {
                        v["decision"] = Value::Null;
                        v["reopened"] = json!(why);
                        v["former"] = stored.map(shape).into();
                    }
                }
                v
            })
            .collect();
        let force = r.items.iter().any(|i| i.common.outside.contains(&Outside::ForcePush));
        let go = match plan(r, rec) {
            Ok(p) => json!({"allowed": true, "blocked": [], "shown": p.shown, "force_push": force, "items": p.items, "actions": actions_json(&p.actions, Some(r))}),
            Err(blocked) => json!({"allowed": false, "blocked": blocked, "shown": null, "force_push": force, "items": [], "actions": []}),
        };
        let sent = rec.go.as_ref().map(|g| go_json(g, changed(r, rec, g).as_deref()));
        let past: Vec<Value> = rec.past.iter().map(|g| go_json(g, Some("replaced by a later go"))).collect();
        json!({
            "name": r.name, "id": r.id, "example": r.example, "repo": r.repo, "pr": r.pr, "branch": r.branch, "title": r.title, "base": r.base, "head": r.head,
            "checks": r.checks, "items": items, "go": go, "sent": sent, "past": past,
        })
    }

    /// `GET /api/review/<name>`: the file's items with their hashes and decisions, what a go would record, and the go given.
    pub fn view(&self, name: &str) -> Result<Value, ReviewError> {
        let _lock = self.lock()?;
        let r = self.review(name)?;
        let mut rec = self.record(name)?;
        if settle(&r, &mut rec) {
            self.save(name, &rec)?;
        }
        Ok(self.view_of(&r, &rec))
    }

    /// The user's decision on one item, from the page's tap: `item`, the `hash` the page showed, `action`, and `text` or `note`.
    pub fn decide(&self, name: &str, body: &Map<String, Value>, now: f64) -> Result<Value, ReviewError> {
        let text_of = |key: &str| match body.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(other) => refuse(400, format!("`{key}` must be a text, not {other}")),
        };
        let (Some(id), Some(hash), Some(head)) = (text_of("item")?, text_of("hash")?, text_of("head")?) else {
            return refuse(400, "send `item`, the item's id, with `hash` and `head`: the item's hash and the commit the page showed");
        };
        let action: Action = match body.get("action") {
            Some(a) => serde_json::from_value(a.clone()).map_err(|_| ReviewError::new(400, format!("`action` must be approve, change or no_reply, not {a}")))?,
            None => return refuse(400, "send `action`: approve, change or no_reply"),
        };
        let (text, note) = (text_of("text")?, text_of("note")?.filter(|n| !n.trim().is_empty()));
        let _lock = self.lock()?;
        let r = self.review(name)?;
        let id = ItemId(id);
        let Some(it) = r.items.iter().find(|i| i.common.id == id) else { return refuse(404, format!("the review has no item `{}`", id.0)) };
        if it.hash.0 != hash {
            return refuse(409, format!("item `{}` changed since the page showed it: look at it again", id.0));
        }
        if head != r.head.0 {
            return refuse(409, format!("the commit to push is now {}, and the page showed {head}: look at it again", r.head.0));
        }
        let to_user = matches!(it.kind, Kind::ToUser(_));
        if to_user && action == Action::Approve && !it.common.outside.iter().any(|a| a.sends_text()) {
            return refuse(400, format!("item `{}` posts nothing (its `outside` names no post), so a reply to it would go nowhere: choose \"No reply needed\"", id.0));
        }
        let text = match (action, to_user) {
            (Action::Approve, true) => match text {
                Some(t) if !t.trim().is_empty() => Some(t),
                _ => return refuse(400, "a reply in your own words needs its text; choose \"No reply needed\" to send none"),
            },
            // an approval that names no text approves the draft as shown
            (Action::Approve, false) => text.or_else(|| it.common.text.clone()),
            (Action::NoReply, true) => None,
            (Action::NoReply, false) => return refuse(400, "no_reply is for a `to_user` item only"),
            (Action::Change, true) => return refuse(400, "a `to_user` item takes your reply or no reply: there is no draft to change"),
            (Action::Change, false) => {
                if note.is_none() {
                    return refuse(400, "asking for a change needs a note that says what to change");
                }
                None
            }
        };
        let mut rec = self.record(name)?;
        settle(&r, &mut rec);
        if let Some(g) = rec.go.as_mut().filter(|g| g.void.is_none()) {
            g.void = Some(format!("item `{}` was decided again after the go", id.0));
        }
        rec.decisions.insert(id, Decision { action, text, note, t: now, hash: it.hash.clone(), head: r.head.clone() });
        self.save(name, &rec)?;
        Ok(self.view_of(&r, &rec))
    }

    /// The go, from the page's tap on the last screen: `shown` is the hash of the list the page drew.
    pub fn go(&self, name: &str, shown: Option<&str>, now: f64) -> Result<Value, ReviewError> {
        let _lock = self.lock()?;
        let r = self.review(name)?;
        let mut rec = self.record(name)?;
        let p = plan(&r, &rec).map_err(|blocked| ReviewError::new(409, format!("the go is refused: {}", blocked.join("; "))))?;
        if shown != Some(p.shown.as_str()) {
            return refuse(409, "the list changed since the page showed it: look at it again");
        }
        if !p.actions.is_empty() && p.actions.iter().all(|a| a.outcome.is_some()) {
            return refuse(409, "everything on this list was done under a go already given");
        }
        if let Some(g) = &rec.go {
            if changed(&r, &rec, g).is_none() {
                match g.state(false) {
                    GoState::Failed | GoState::Void => {}
                    GoState::Done => return refuse(409, "everything on this list was done under the go already given, and nothing changed since"),
                    s => return refuse(409, format!("a go for this list is already recorded ({})", s.name())),
                }
            }
        }
        let go = Go { t: now, base: r.base.clone(), head: r.head.clone(), branch: r.branch.clone(), frame: r.frame.clone(), items: p.items, shown: p.shown, actions: p.actions, force_confirmed: None, void: None };
        if let Some(old) = rec.go.replace(go) {
            rec.past.push(old);
        }
        self.save(name, &rec)?;
        Ok(self.view_of(&r, &rec))
    }

    /// The second tap a force push needs, on the go already recorded for the list the page shows.
    pub fn confirm_force(&self, name: &str, shown: Option<&str>, now: f64) -> Result<Value, ReviewError> {
        let _lock = self.lock()?;
        let r = self.review(name)?;
        let mut rec = self.record(name)?;
        let why = rec.go.as_ref().and_then(|g| changed(&r, &rec, g));
        let Some(go) = rec.go.as_mut() else { return refuse(409, "there is no go to confirm") };
        if let Some(why) = why {
            return refuse(409, format!("the go is void: {why}"));
        }
        if shown != Some(go.shown.as_str()) {
            return refuse(409, "the list changed since the page showed it: look at it again");
        }
        if go.state(false) != GoState::NeedsForce {
            return refuse(409, "this go waits for no force-push confirmation");
        }
        go.force_confirmed = Some(now);
        self.save(name, &rec)?;
        Ok(self.view_of(&r, &rec))
    }

    /// The go as the acting agent reads it: the record checked against the review file now. `Err` says why there is nothing to act on.
    pub fn sent(&self, name: &str) -> Result<Result<Value, String>, ReviewError> {
        let _lock = self.lock()?;
        let r = self.review(name)?;
        let mut rec = self.record(name)?;
        if settle(&r, &mut rec) {
            self.save(name, &rec)?;
        }
        Ok(standing(&r, &rec).map(|g| {
            let mut v = go_json(g, None);
            v["name"] = json!(r.name);
            v["repo"] = json!(r.repo);
            v["pr"] = json!(r.pr);
            v["title"] = json!(r.title);
            v
        }))
    }

    /// Write how action `n` (from 1) of the go ended: once, and in order. An act already made is recorded even when the go has
    /// become void since the agent read it (`Ok(Some(why))` then tells the agent to act on nothing more) or the file is gone.
    pub fn outcome(&self, name: &str, n: usize, outcome: Outcome) -> Result<Option<String>, ReviewError> {
        if let Outcome::Done { link, .. } = &outcome {
            if !(link.starts_with("https://") || link.starts_with("http://")) || link.contains(char::is_whitespace) {
                return refuse(400, format!("a done action names its link (the commit, comment or pull request), not `{link}`"));
            }
        }
        if !super::name_ok(name) {
            return refuse(404, format!("no review file is named {name}"));
        }
        let _lock = self.lock()?;
        let mut rec = self.record(name)?;
        // fallback: a review file that is gone or refused now changes nothing about what was done under the recorded go
        if let Ok(r) = self.review(name) {
            settle(&r, &mut rec);
        }
        let Some(go) = rec.go.as_mut() else { return refuse(409, "no go is recorded for this review") };
        if go.has_force() && go.force_confirmed.is_none() {
            return refuse(409, "the go waits for the user's second tap, which a force push needs: nothing was to be done under it");
        }
        if go.actions.iter().any(|a| matches!(a.outcome, Some(Outcome::Failed { .. }))) {
            return refuse(409, "the go is spent: an action failed under it, and the user decides what comes next");
        }
        if n == 0 || n > go.actions.len() {
            return refuse(400, format!("the go has actions 1 to {}", go.actions.len()));
        }
        if go.actions[n - 1].outcome.is_some() {
            return refuse(409, format!("action {n} has its outcome already: an outcome is written once"));
        }
        let next = go.actions.iter().position(|a| a.outcome.is_none()).expect("action n has no outcome") + 1;
        if n != next {
            return refuse(409, format!("action {next} comes first: the actions run in order"));
        }
        go.actions[n - 1].outcome = Some(outcome);
        let void = go.void.clone();
        self.save(name, &rec)?;
        Ok(void)
    }

    /// What the review folder holds, by name, size and time: one half of the routes' version. The folder may be on a slow disk.
    pub fn files_stamp(&self) -> Result<String, String> {
        match &self.dir {
            Some(d) => stamp_of(d, SUFFIX),
            None => Ok("unset".into()), // fallback: without a review folder there is nothing to stamp, and the list says so
        }
    }

    /// What the records hold, by name, size and time: the other half.
    pub fn records_stamp(&self) -> Result<String, String> {
        stamp_of(&self.own, ".json")
    }
}

/// Name, size, time and inode of each file of `dir` whose name ends in `suffix`, sorted.
fn stamp_of(dir: &Path, suffix: &str) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("none".into()), // fallback: a folder not made yet holds nothing
        Err(e) => return Err(format!("cannot list {}: {e}", dir.display())),
    };
    let mut rows = vec![];
    for e in rd {
        let e = e.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(suffix) {
            continue;
        }
        let m = match e.metadata() {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue, // fallback: a file removed since the listing is not there
            Err(err) => return Err(format!("cannot stat {}: {err}", e.path().display())),
        };
        rows.push(format!("{name}\t{}\t{}\t{}\t{}\n", m.len(), m.mtime(), m.mtime_nsec(), m.ino()));
    }
    rows.sort();
    Ok(rows.concat())
}

/// The go an agent may act on now, or why there is none.
fn standing<'a>(r: &Review, rec: &'a Record) -> Result<&'a Go, String> {
    let Some(g) = &rec.go else { return Err("no go is recorded for this review".into()) };
    if let Some(why) = changed(r, rec, g) {
        return Err(format!("the go is void: {why}"));
    }
    match g.state(false) {
        GoState::Ready | GoState::Acting => Ok(g),
        GoState::NeedsForce => Err("the go waits for the user's second tap, which a force push needs".into()),
        GoState::Done => Err("the go is used: every action has its outcome".into()),
        GoState::Failed => Err("the go is spent: an action failed under it, and the user decides what comes next".into()),
        GoState::Void => Err("the go is void".into()),
    }
}

/// Read `<name>.review.json` of `dir`: 404 when there is none, the inner error when the file is refused.
fn read_file(dir: &Path, name: &str) -> Result<Result<Review, String>, ReviewError> {
    let file = format!("{name}{SUFFIX}");
    let p = dir.join(&file);
    let m = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return refuse(404, format!("no review file is named {name}")),
        Err(e) => return refuse(500, format!("cannot read {}: {e}", p.display())),
    };
    if !m.is_file() {
        return Ok(Err("not a plain file".into()));
    }
    if m.len() > super::FILE_MAX {
        return Ok(Err(format!("the file holds {} bytes; a review file holds at most {}", m.len(), super::FILE_MAX)));
    }
    match std::fs::read(&p) {
        Ok(bytes) => Ok(parse(&file, &bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => refuse(404, format!("no review file is named {name}")),
        Err(e) => refuse(500, format!("cannot read {}: {e}", p.display())),
    }
}
