//! Pull-request review files (format 1) and the user's record on them. An agent writes `<id>.review.json` into the folder the
//! config key `review_dir` names: one item per change or reply that would leave this PC. The dashboard page shows the items, the
//! user decides each one and gives the go, and the agent acts on the go it reads back from here (`job review go`). This module
//! reads and checks the files ([`parse`]), computes each item's hash ([`item_hash`]) and keeps the record ([`store`]). It posts
//! and pushes nothing, and no command writes a decision or a go: only the page's own tap does (`web::review`).

pub mod cli;
pub mod store;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// The only format this server reads.
pub const FORMAT: u64 = 1;
/// A review file's name ends in this.
pub const SUFFIX: &str = ".review.json";
/// What the name of an example carries before [`SUFFIX`]; an example can never be sent.
pub const EXAMPLE_MARK: &str = ".example";
/// The most a review file may hold.
pub const FILE_MAX: u64 = 2 * 1024 * 1024;

/// A refusal, with the HTTP code the page's routes answer it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewError {
    pub code: u16,
    pub msg: String,
}

impl ReviewError {
    pub fn new(code: u16, msg: impl Into<String>) -> ReviewError {
        ReviewError { code, msg: msg.into() }
    }
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub fn refuse<T>(code: u16, msg: impl Into<String>) -> Result<T, ReviewError> {
    Err(ReviewError::new(code, msg))
}

/// The hash of one item as shown, which only the server computes: lower-case hex SHA-256 of [`canonical`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemHash(pub String);

/// An item's id, unique in its file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(pub String);

/// A commit as the file names it (`base`, `head`): 7 to 40 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Commit(pub String);

/// What an item would do outside this PC, in the order the file lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outside {
    Push,
    ForcePush,
    PostReply,
    PostComment,
    EditDescription,
    OpenDraftPr,
}

impl Outside {
    pub const ALL: [Outside; 6] = [Outside::Push, Outside::ForcePush, Outside::PostReply, Outside::PostComment, Outside::EditDescription, Outside::OpenDraftPr];

    pub fn name(self) -> &'static str {
        match self {
            Outside::Push => "push",
            Outside::ForcePush => "force_push",
            Outside::PostReply => "post_reply",
            Outside::PostComment => "post_comment",
            Outside::EditDescription => "edit_description",
            Outside::OpenDraftPr => "open_draft_pr",
        }
    }

    /// Moves the branch: runs once for the file, before anything is posted, and is reopened by a new `head`.
    pub fn moves_branch(self) -> bool {
        matches!(self, Outside::Push | Outside::ForcePush)
    }

    /// Sends the item's text: with an empty text it does not run.
    pub fn sends_text(self) -> bool {
        !self.moves_branch()
    }
}

/// The kinds of item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KindName {
    /// The maintainer wrote to the user: the reply is the user's own words, never a draft.
    ToUser,
    /// A change the maintainer asked for, with the drafted reply.
    Requested,
    /// A change of our own.
    Ours,
}

impl KindName {
    pub fn name(self) -> &'static str {
        match self {
            KindName::ToUser => "to_user",
            KindName::Requested => "requested",
            KindName::Ours => "ours",
        }
    }

    fn parse(t: &str) -> Option<KindName> {
        [KindName::ToUser, KindName::Requested, KindName::Ours].into_iter().find(|k| k.name() == t)
    }

    /// The fields this kind adds to [`COMMON`].
    fn fields(self) -> &'static [&'static str] {
        match self {
            KindName::ToUser => &["comment", "short"],
            KindName::Requested => &["comment", "before", "after", "code"],
            KindName::Ours => &["why", "before", "after", "code", "text_before"],
        }
    }
}

/// The fields every item may carry.
const COMMON: [&str; 10] = ["id", "kind", "by", "date", "title", "outside", "url", "text", "text_label", "footer"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Common {
    pub id: ItemId,
    pub by: String,
    pub date: String,
    pub title: String,
    pub outside: Vec<Outside>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub text_label: Option<String>,
    #[serde(default)]
    pub footer: Option<String>,
}

/// One file's code before and after.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Code {
    pub file: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToUser {
    pub comment: String,
    #[serde(default)]
    pub short: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requested {
    pub comment: String,
    pub before: String,
    pub after: String,
    #[serde(default)]
    pub code: Option<Vec<Code>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ours {
    pub why: String,
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub code: Option<Vec<Code>>,
    #[serde(default)]
    pub text_before: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Kind {
    ToUser(ToUser),
    Requested(Requested),
    Ours(Ours),
}

impl Kind {
    pub fn name(&self) -> KindName {
        match self {
            Kind::ToUser(_) => KindName::ToUser,
            Kind::Requested(_) => KindName::Requested,
            Kind::Ours(_) => KindName::Ours,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub common: Common,
    pub kind: Kind,
    pub hash: ItemHash,
    /// The item as the file holds it: what the page shows and what the hash is of.
    pub raw: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    format: u64,
    id: String,
    #[serde(default)]
    example: Option<bool>,
    repo: String,
    #[serde(default)]
    pr: Option<u64>,
    branch: String,
    title: String,
    base: Commit,
    head: Commit,
    #[serde(default)]
    checks: Option<Vec<String>>,
    items: Vec<Value>,
}

/// A review file that passed every check.
#[derive(Debug, Clone)]
pub struct Review {
    /// The file's name without [`SUFFIX`]: the key of its routes and of its record.
    pub name: String,
    pub id: String,
    pub example: bool,
    pub repo: String,
    pub pr: Option<u64>,
    pub branch: String,
    pub title: String,
    pub base: Commit,
    pub head: Commit,
    /// The checks that passed on `head`; without any the go is refused.
    pub checks: Vec<String>,
    pub items: Vec<Item>,
    /// The hash of everything in the file but its items: a go is void when it changes.
    pub frame: String,
}

macro_rules! rx {
    ($re:literal) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        R.get_or_init(|| Regex::new($re).expect("static pattern"))
    }};
}

/// A name a route, a file and a record can carry: one path segment of plain characters.
pub fn name_ok(name: &str) -> bool {
    rx!(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,199}$").is_match(name)
}

/// `v` in the fixed form the hash is of: keys sorted, no spaces, strings and numbers as JSON writes them.
pub fn canonical(v: &Value) -> String {
    fn put(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).expect("a string serialises"));
                    out.push(':');
                    put(&m[k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    put(x, out);
                }
                out.push(']');
            }
            scalar => out.push_str(&serde_json::to_string(scalar).expect("a scalar serialises")),
        }
    }
    let mut out = String::new();
    put(v, &mut out);
    out
}

/// The hash of an item: of the whole item as the file holds it, so any change to what the user is shown is a new hash.
pub fn item_hash(item: &Value) -> ItemHash {
    ItemHash(crate::gocard::sha256::hex(canonical(item).as_bytes()))
}

fn item(n: usize, v: &Value) -> Result<Item, String> {
    let Value::Object(raw) = v else { return Err(format!("item {n} is not an object")) };
    let label = match raw.get("id").and_then(Value::as_str) {
        Some(id) => format!("item {n} (`{id}`)"),
        None => format!("item {n}"),
    };
    let kind = match raw.get("kind") {
        Some(Value::String(k)) => KindName::parse(k).ok_or_else(|| format!("{label}: unknown kind `{k}` (the kinds are to_user, requested, ours)"))?,
        Some(other) => return Err(format!("{label}: `kind` is {other}, not one of to_user, requested, ours")),
        None => return Err(format!("{label}: missing field `kind`")),
    };
    if let Some(k) = raw.keys().find(|k| !COMMON.contains(&k.as_str()) && !kind.fields().contains(&k.as_str())) {
        return Err(format!("{label}: unknown field `{k}` (a `{}` item takes {} and {})", kind.name(), COMMON.join(", "), kind.fields().join(", ")));
    }
    let (mut common, mut own) = (Map::new(), Map::new());
    for (k, v) in raw {
        if kind.fields().contains(&k.as_str()) {
            own.insert(k.clone(), v.clone());
        } else if k != "kind" {
            common.insert(k.clone(), v.clone());
        }
    }
    let bad = |e: serde_json::Error| format!("{label}: {e}");
    let common: Common = serde_json::from_value(Value::Object(common)).map_err(bad)?;
    let own = Value::Object(own);
    let kind = match kind {
        KindName::ToUser => Kind::ToUser(serde_json::from_value(own).map_err(bad)?),
        KindName::Requested => Kind::Requested(serde_json::from_value(own).map_err(bad)?),
        KindName::Ours => Kind::Ours(serde_json::from_value(own).map_err(bad)?),
    };
    if !name_ok(&common.id.0) {
        return Err(format!("{label}: the id must be 1 to 200 letters, digits, `.`, `_` or `-`"));
    }
    for (i, a) in common.outside.iter().enumerate() {
        if common.outside[..i].contains(a) {
            return Err(format!("{label}: `outside` names `{}` twice", a.name()));
        }
    }
    let sends = common.outside.iter().copied().find(|a| a.sends_text());
    match &kind {
        Kind::ToUser(_) => {
            if common.text.is_some() || common.footer.is_some() {
                return Err(format!("{label}: a `to_user` item carries no draft: `text` must be null and there is no `footer`, because the reply is the user's own words"));
            }
        }
        _ => {
            if let (Some(a), None) = (sends, &common.text) {
                return Err(format!("{label}: `{}` sends the item's `text`, and the item has none", a.name()));
            }
        }
    }
    if common.outside.contains(&Outside::PostReply) {
        match common.url.as_deref() {
            Some(u) if u.starts_with("https://") => {}
            Some(u) => return Err(format!("{label}: `url` must be the https address of the comment `post_reply` answers, not `{u}`")),
            None => return Err(format!("{label}: `post_reply` needs `url`, the comment it answers")),
        }
    }
    Ok(Item { common, kind, hash: item_hash(v), raw: raw.clone() })
}

/// Read one review file's bytes; `file` is its name in the folder. The error is the reason the file is refused.
pub fn parse(file: &str, bytes: &[u8]) -> Result<Review, String> {
    let name = file.strip_suffix(SUFFIX).ok_or_else(|| format!("a review file's name ends in `{SUFFIX}`"))?;
    if !name_ok(name) {
        return Err(format!("the name before `{SUFFIX}` must be 1 to 200 letters, digits, `.`, `_` or `-`"));
    }
    let v: Value = serde_json::from_slice(bytes).map_err(|e| format!("not JSON: {e}"))?;
    let Value::Object(top) = &v else { return Err("the file is not a JSON object".into()) };
    // the format first: a file of another format is told so, not that its fields are unknown
    match top.get("format") {
        Some(f) if f.as_u64() == Some(FORMAT) => {}
        Some(f) => return Err(format!("`format` is {f}: this server reads format {FORMAT} only")),
        None => return Err("missing field `format`".into()),
    }
    let head: Head = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
    assert_eq!(head.format, FORMAT, "checked above");
    let example = head.example == Some(true);
    let named_example = name.ends_with(EXAMPLE_MARK);
    if example != named_example {
        return Err(if example {
            format!("`example` is true, so the file's name must end in `{EXAMPLE_MARK}{SUFFIX}`")
        } else {
            format!("the file's name ends in `{EXAMPLE_MARK}{SUFFIX}`, so it must carry `\"example\": true`")
        });
    }
    let expect = if example { format!("{}{EXAMPLE_MARK}", head.id) } else { head.id.clone() };
    if expect != name {
        return Err(format!("`id` is `{}`, so the file's name must be `{expect}{SUFFIX}`", head.id));
    }
    if !rx!(r"^[\w.-]+/[\w.-]+$").is_match(&head.repo) {
        return Err(format!("`repo` must look like owner/name, not `{}`", head.repo));
    }
    if !rx!(r"^[\w.-]+:[\w./-]+$").is_match(&head.branch) {
        return Err(format!("`branch` must look like owner:name (what a push goes to), not `{}`", head.branch));
    }
    for (key, c) in [("base", &head.base), ("head", &head.head)] {
        if !rx!(r"^[0-9a-f]{7,40}$").is_match(&c.0) {
            return Err(format!("`{key}` must be a commit, 7 to 40 hex digits, not `{}`", c.0));
        }
    }
    if head.items.is_empty() {
        return Err("`items` is empty: there is nothing to review".into());
    }
    let mut items: Vec<Item> = vec![];
    for (i, raw) in head.items.iter().enumerate() {
        let it = item(i + 1, raw)?;
        if items.iter().any(|x| x.common.id == it.common.id) {
            return Err(format!("two items have the id `{}`", it.common.id.0));
        }
        items.push(it);
    }
    let names = |a: Outside| items.iter().any(|i| i.common.outside.contains(&a));
    if names(Outside::Push) && names(Outside::ForcePush) {
        return Err("the file names both `push` and `force_push`: a file has one or the other".into());
    }
    for once in [Outside::OpenDraftPr, Outside::EditDescription] {
        if items.iter().filter(|i| i.common.outside.contains(&once)).count() > 1 {
            return Err(format!("two items name `{}`: a file does it once", once.name()));
        }
    }
    if names(Outside::OpenDraftPr) && head.pr.is_some() {
        return Err("`open_draft_pr` is for a new pull request, and the file names `pr`".into());
    }
    if head.pr.is_none() && !names(Outside::OpenDraftPr) {
        if let Some(a) = [Outside::PostReply, Outside::PostComment, Outside::EditDescription].into_iter().find(|a| names(*a)) {
            return Err(format!("`{}` needs a pull request: the file has no `pr` and no `open_draft_pr`", a.name()));
        }
    }
    let mut frame = top.clone();
    frame.remove("items");
    Ok(Review {
        name: name.to_string(),
        id: head.id,
        example,
        repo: head.repo,
        pr: head.pr,
        branch: head.branch,
        title: head.title,
        base: head.base,
        head: head.head,
        checks: head.checks.into_iter().flatten().filter(|c| !c.trim().is_empty()).collect(), // fallback: a file without `checks` has none, and the go is refused for it
        items,
        frame: crate::gocard::sha256::hex(canonical(&Value::Object(frame)).as_bytes()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_fixed_form_sorts_keys_and_has_no_spaces() {
        let a: Value = serde_json::from_str(r#"{ "b": [1, {"z": null, "a": "x y"}], "a": 1.50, "c": "é\n" }"#).unwrap();
        assert_eq!(canonical(&a), "{\"a\":1.50,\"b\":[1,{\"a\":\"x y\",\"z\":null}],\"c\":\"é\\n\"}");
        let b: Value = serde_json::from_str(r#"{"c":"é\n","a":1.50,"b":[1,{"a":"x y","z":null}]}"#).unwrap();
        assert_eq!(item_hash(&a), item_hash(&b));
        assert_ne!(item_hash(&a), item_hash(&json!({"a": 1.5})));
        // the order of a list is part of what is shown
        assert_ne!(item_hash(&json!([1, 2])), item_hash(&json!([2, 1])));
    }

    #[test]
    fn every_action_has_its_own_name_and_an_unknown_one_is_named() {
        for a in Outside::ALL {
            assert_eq!(serde_json::to_value(a).unwrap(), json!(a.name()));
        }
        let e = serde_json::from_value::<Outside>(json!("merge")).unwrap_err().to_string();
        assert!(e.contains("merge"), "{e}");
    }
}
