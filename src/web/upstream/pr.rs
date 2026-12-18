//! Pull requests as plain items and as pictures (job.py 8725-9340): the poll's rows (`gh_pr_item`), the figures a row shows, the
//! GraphQL queries (read-only), and the picture of one pull request (files, pushes, review marks, CI). Pure functions of GitHub's
//! answers, so every one is tested on a recorded answer.

use super::jv::{cut, first, get, gh_ts, int, list, num, obj, py_id, s, truthy};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

pub const RECENT_DAYS: f64 = 14.0;
pub const VIEW_COMMITS: usize = 50;
const BAD: [&str; 2] = ["FAILURE", "ERROR"];
const PENDING: [&str; 2] = ["PENDING", "EXPECTED"];
const FAIL: [&str; 5] = ["FAILURE", "ERROR", "TIMED_OUT", "STARTUP_FAILURE", "ACTION_REQUIRED"];
const STOP: [&str; 2] = ["CANCELLED", "STALE"];
const SKIP: [&str; 2] = ["SKIPPED", "NEUTRAL"];
const PASS: [&str; 1] = ["SUCCESS"];
const WAIT: [&str; 6] = ["PENDING", "QUEUED", "IN_PROGRESS", "WAITING", "REQUESTED", "EXPECTED"];
const CI_KEYS: [&str; 5] = ["pass", "fail", "stop", "skip", "pend"];

pub fn repo_label(name: &str) -> String {
    match name.to_lowercase().as_str() {
        "celeritas-project/celeritas" => return "Celeritas".into(),
        "geant4/geant4" => return "Geant4".into(),
        _ => {}
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r"[-_]+").expect("static regex"));
    let last = name.rsplit('/').next().expect("rsplit yields one piece");
    let l = r.replace_all(last, " ").trim().to_string();
    if l.is_empty() {
        name.to_string()
    } else {
        l
    }
}

pub fn pr_key(i: &Value) -> String {
    format!("{}#{}", s(get(i, "repo")), py_id(get(i, "number")))
}

fn nodes(c: &Value) -> Vec<&Value> {
    list(get(c, "nodes")).iter().filter(|n| truthy(n)).collect()
}

fn login(a: &Value) -> &str {
    s(get(a, "login"))
}

/// A person other than me: bots such as codecov do not count as a reviewer.
fn other(a: &Value, me: &str) -> bool {
    let lg = login(a);
    !lg.is_empty() && lg.to_lowercase() != me.to_lowercase() && !lg.ends_with("[bot]") && s(get(a, "__typename")) != "Bot"
}

fn ago(secs: f64) -> String {
    if secs < 3600.0 {
        return "just now".into();
    }
    if secs < 86400.0 {
        return format!("{} h ago", (secs / 3600.0) as i64);
    }
    let d = (secs / 86400.0) as i64;
    if d == 1 {
        "yesterday".into()
    } else {
        format!("{d} days ago")
    }
}

fn rollup(commit: &Value) -> Value {
    let st = s(get(get(commit, "statusCheckRollup"), "state"));
    if BAD.contains(&st) {
        json!("failing")
    } else if PENDING.contains(&st) {
        json!("running")
    } else if st == "SUCCESS" {
        json!("passing")
    } else {
        Value::Null
    }
}

fn base(pr: &Value) -> Map<String, Value> {
    let repo = s(get(get(pr, "repository"), "nameWithOwner"));
    let mut m = Map::new();
    m.insert("repo".into(), json!(repo));
    m.insert("repo_label".into(), json!(repo_label(repo)));
    m.insert("number".into(), get(pr, "number").clone());
    m.insert("title".into(), json!(s(get(pr, "title")).trim()));
    m.insert("url".into(), json!(s(get(pr, "url"))));
    m.insert("draft".into(), json!(truthy(get(pr, "isDraft"))));
    m.insert("updated".into(), json!(gh_ts(get(pr, "updatedAt")) as i64));
    m
}

fn commit0(pr: &Value) -> &Value {
    get(first(get(get(pr, "commits"), "nodes")), "commit")
}

/// One of my PRs (GraphQL shape) as a row: status text, rank (0 needs you, 1 waiting, 2 recent), reason, ci. `seen`: when the user
/// tapped Seen on this PR; a comment counts as new only if it is newer than my last activity and newer than `seen`.
pub fn pr_item(pr: &Value, me: &str, now: f64, seen: f64) -> Value {
    let mut item = base(pr);
    let state = s(get(pr, "state"));
    if state == "MERGED" || state == "CLOSED" {
        let merged = state == "MERGED";
        let t = gh_ts(get(pr, if merged { "mergedAt" } else { "closedAt" }));
        let t = if t != 0.0 { t } else { item["updated"].as_f64().expect("updated is a number") };
        item.insert("status".into(), json!(format!("{}{}", if merged { "Merged " } else { "Closed " }, ago(now - t))));
        item.insert("rank".into(), json!(2));
        item.insert("reason".into(), json!(if merged { "merged" } else { "closed" }));
        item.insert("ci".into(), Value::Null);
        item.insert("updated".into(), json!(t as i64));
        item.extend(figs(pr));
        return Value::Object(item);
    }
    let commit = commit0(pr);
    let ci = rollup(commit);
    let mut mine = vec![gh_ts(get(pr, "createdAt")), gh_ts(get(commit, "committedDate"))];
    let mut theirs: Vec<f64> = vec![];
    let mut note = |a: &Value, t: f64, counts: bool| {
        if login(a) == me {
            mine.push(t);
        } else if counts && other(a, me) {
            theirs.push(t);
        }
    };
    for c in nodes(get(pr, "comments")) {
        note(get(c, "author"), gh_ts(get(c, "createdAt")), true);
    }
    for r in nodes(get(pr, "reviews")) {
        if s(get(r, "state")) != "PENDING" {
            let st = s(get(r, "state"));
            note(get(r, "author"), gh_ts(get(r, "submittedAt")), st == "COMMENTED" || st == "CHANGES_REQUESTED");
        }
    }
    for th in nodes(get(pr, "reviewThreads")) {
        for c in nodes(get(th, "comments")) {
            note(get(c, "author"), gh_ts(get(c, "createdAt")), !truthy(get(th, "isResolved")));
        }
    }
    let last_mine = mine.iter().cloned().fold(f64::MIN, f64::max);
    let bar = last_mine.max(seen);
    let fresh_t: Vec<f64> = theirs.into_iter().filter(|t| *t > bar).collect();
    let fresh = fresh_t.len();
    let draft = truthy(get(pr, "isDraft"));
    let decision = s(get(pr, "reviewDecision"));
    let ci_s = s(&ci);
    let (status, rank, reason): (String, i64, &str) = if decision == "CHANGES_REQUESTED" {
        ("Changes requested".into(), 0, "changes_requested")
    } else if ci_s == "failing" {
        ("CI failing".into(), 0, "ci_failing")
    } else if s(get(pr, "mergeable")) == "CONFLICTING" {
        ("Merge conflict".into(), 0, "conflict")
    } else if fresh > 0 {
        (format!("{fresh} new comment{}", if fresh > 1 { "s" } else { "" }), 0, "comments")
    } else if decision == "APPROVED" {
        ("Approved \u{2014} ready to merge".into(), 1, "approved")
    } else if ci_s == "running" {
        ("CI running".into(), 1, "ci_running")
    } else if draft {
        ("Draft".into(), 1, "draft")
    } else {
        let d = ((now - last_mine) / 86400.0).floor() as i64;
        let tail = if d >= 1 { format!(" \u{b7} {d} day{}", if d != 1 { "s" } else { "" }) } else { String::new() };
        (format!("Waiting for review{tail}"), 1, "waiting")
    };
    item.insert("status".into(), json!(status));
    item.insert("rank".into(), json!(rank));
    item.insert("reason".into(), json!(reason));
    item.insert("ci".into(), ci);
    item.insert("sha".into(), json!(s(get(pr, "headRefOid"))));
    item.extend(figs(pr));
    if reason == "comments" {
        item.insert("newest".into(), json!(fresh_t.iter().cloned().fold(f64::MIN, f64::max) as i64));
    }
    Value::Object(item)
}

pub fn requested_item(pr: &Value) -> Value {
    let by = match login(get(pr, "author")) {
        "" => "someone",
        x => x,
    };
    let mut m = base(pr);
    m.insert("status".into(), json!(format!("Review requested by {by}")));
    m.insert("rank".into(), json!(0));
    m.insert("reason".into(), json!("review_requested"));
    m.insert("ci".into(), Value::Null);
    m.insert("by".into(), json!(by));
    Value::Object(m)
}

/// A repo's default branch if its CI is failing or running, else None.
pub fn ci_item(repo: &Value) -> Option<Value> {
    let r = get(repo, "defaultBranchRef");
    let tip = get(r, "target");
    let ci = rollup(tip);
    let ci = s(&ci);
    if ci.is_empty() || ci == "passing" {
        return None;
    }
    let name = s(get(repo, "nameWithOwner"));
    let br = match s(get(r, "name")) {
        "" => "main",
        b => b,
    };
    let url = match s(get(tip, "url")) {
        "" => format!("https://github.com/{name}"),
        u => u.to_string(),
    };
    Some(json!({"repo": name, "name": name.rsplit('/').next().expect("one piece"), "repo_label": repo_label(name), "branch": br,
        "status": format!("{br} CI {ci}"), "rank": if ci == "failing" { 0 } else { 1 },
        "reason": if ci == "failing" { "ci_failing" } else { "ci_running" }, "url": url,
        "headline": cut(s(get(tip, "messageHeadline")), 120), "updated": gh_ts(get(tip, "committedDate")) as i64}))
}

const AUTH: &str = "author{login __typename}";

fn ci_fragment() -> &'static str {
    "statusCheckRollup{state contexts(first:1){checkRunCountsByState{state count} statusContextCountsByState{state count}}}"
}

pub fn query_prs(me: &str, since: &str) -> String {
    let frag = format!(
        "fragment PRF on PullRequest {{ repository{{nameWithOwner}} number title url isDraft state mergedAt closedAt updatedAt createdAt \
         reviewDecision mergeable headRefOid changedFiles additions deletions {AUTH} commits(last:1){{nodes{{commit{{committedDate {ci}}}}}}} \
         reviews(last:10){{nodes{{{AUTH} state submittedAt}}}} comments(last:5){{nodes{{{AUTH} createdAt}}}} \
         reviewThreads(last:20){{totalCount nodes{{isResolved comments(last:1){{nodes{{{AUTH} createdAt}}}}}}}} \
         reviewRequests{{totalCount}} }} \
         fragment REQ on PullRequest {{ repository{{nameWithOwner}} number title url isDraft state updatedAt createdAt author{{login}} }} ",
        ci = ci_fragment());
    let q = |t: String| serde_json::to_string(&t).expect("a string serialises");
    format!(
        "{frag}query {{ open: search(query: {o}, type: ISSUE, first: 50) {{ nodes {{ ...PRF }} }} \
         recent: search(query: {r}, type: ISSUE, first: 30) {{ nodes {{ ...PRF }} }} \
         requested: search(query: {rq}, type: ISSUE, first: 20) {{ nodes {{ ...REQ }} }} }}",
        o = q(format!("is:pr author:{me} is:open sort:updated-desc")),
        r = q(format!("is:pr author:{me} is:closed updated:>{since} sort:updated-desc")),
        rq = q(format!("is:pr is:open review-requested:{me} sort:updated-desc")))
}

pub const QUERY_REPOS: &str = "query { viewer { repositories(first: 15, ownerAffiliations: OWNER, isFork: false, isArchived: false, \
    orderBy: {field: PUSHED_AT, direction: DESC}) { nodes { nameWithOwner isArchived pushedAt \
    defaultBranchRef { name target { ... on Commit { statusCheckRollup { state } committedDate messageHeadline url } } } } } } }";

/// One commit's checks as counts of pass, fail, stop, skip, pend (and `unk` when not zero); None when GitHub has no checks for it.
pub fn ci_counts(roll: &Value) -> Option<Map<String, Value>> {
    let ctx = get(roll, "contexts");
    let mut n: [i64; 6] = [0; 6];
    for key in ["checkRunCountsByState", "statusContextCountsByState"] {
        for e in list(get(ctx, key)) {
            let (c, st) = (int(get(e, "count")), s(get(e, "state")));
            if let Some(c) = c.filter(|c| *c > 0) {
                let slot = if PASS.contains(&st) {
                    0
                } else if FAIL.contains(&st) {
                    1
                } else if STOP.contains(&st) {
                    2
                } else if SKIP.contains(&st) {
                    3
                } else if WAIT.contains(&st) {
                    4
                } else {
                    5
                };
                n[slot] += c;
            }
        }
    }
    if n.iter().sum::<i64>() == 0 {
        return None;
    }
    let mut m = Map::new();
    for (k, v) in CI_KEYS.iter().zip(n) {
        m.insert((*k).into(), json!(v));
    }
    if n[5] != 0 {
        m.insert("unk".into(), json!(n[5]));
    }
    Some(m)
}

fn ci_ok(c: &Value) -> bool {
    match c {
        Value::Object(o) => CI_KEYS.iter().all(|k| o.get(*k).is_some_and(|v| int(v).is_some())),
        _ => false,
    }
}

/// The figures a list row shows: null where GitHub did not say (unknown, never zero).
pub fn figs(pr: &Value) -> Map<String, Value> {
    let commit = commit0(pr);
    let ci = ci_counts(get(commit, "statusCheckRollup"));
    let th = get(pr, "reviewThreads");
    let ns = nodes(th);
    let numf = |k: &str| match int(get(pr, k)) {
        Some(i) => json!(i),
        None => Value::Null,
    };
    let mut m = Map::new();
    m.insert("files".into(), numf("changedFiles"));
    m.insert("added".into(), numf("additions"));
    m.insert("removed".into(), numf("deletions"));
    let c = |k: &str| match &ci {
        Some(c) => c[k].clone(),
        None => Value::Null,
    };
    m.insert("ci_pass".into(), c("pass"));
    m.insert("ci_fail".into(), c("fail"));
    m.insert("ci_total".into(), match &ci {
        Some(c) => json!(c.values().filter_map(Value::as_i64).sum::<i64>()),
        None => Value::Null,
    });
    m.insert("threads_open".into(), match int(get(th, "totalCount")) {
        Some(t) if t as usize <= ns.len() => json!(ns.iter().filter(|t| !truthy(get(t, "isResolved"))).count()),
        _ => Value::Null,
    });
    m.insert("stamp".into(), json!(format!("{}.{}", gh_ts(get(pr, "updatedAt")) as i64, cut(s(get(pr, "headRefOid")), 7))));
    m
}

// ---------------------------------------------------------------- the picture of one pull request

/// The one GraphQL query that reads what the picture needs from one pull request (a query, never a mutation).
pub fn view_query(repo: &str, number: i64) -> Result<String, String> {
    let (owner, name) = repo.split_once('/').ok_or("bad repository name")?;
    let q = |t: &str| serde_json::to_string(t).expect("a string serialises");
    let a = AUTH;
    let text = format!(
        "query {{ repository(owner: {}, name: {}) {{ pullRequest(number: {number}) {{ \
         number title state isDraft updatedAt headRefOid changedFiles additions deletions \
         commits(last: {VIEW_COMMITS}) {{ totalCount nodes {{ commit {{ oid committedDate messageHeadline additions deletions changedFilesIfAvailable \
         parents {{ totalCount }} {ci} }} }} }} \
         tail: commits(last: 3) {{ nodes {{ commit {{ oid statusCheckRollup {{ contexts(first: 100) {{ nodes {{ __typename \
         ... on CheckRun {{ name conclusion }} ... on StatusContext {{ context state }} }} }} }} }} }} }} \
         comments(last: 100) {{ nodes {{ databaseId createdAt body {a} }} }} \
         reviews(last: 100) {{ nodes {{ databaseId state submittedAt body {a} }} }} \
         reviewThreads(last: 100) {{ totalCount nodes {{ isResolved path line originalLine comments(first: 50) {{ nodes {{ databaseId createdAt body {a} \
         pullRequestReview {{ databaseId }} replyTo {{ databaseId }} }} }} }} }} }} }} }}",
        q(owner), q(name), ci = ci_fragment());
    if !text.starts_with("query { repository(") {
        return Err("refusing a GraphQL mutation".into());
    }
    Ok(text)
}

/// A comment as plain text: markdown marks and @mentions removed, one line, cut at a word.
pub fn clean(t: &str, n: usize) -> String {
    static R: OnceLock<[Regex; 4]> = OnceLock::new();
    let r = R.get_or_init(|| {
        [Regex::new(r"`([^`]*)`").expect("static regex"), Regex::new(r"\*\*|__|\$`[^`]*`\$").expect("static regex"),
         Regex::new(r"@(\w+)").expect("static regex"), Regex::new(r"\s+").expect("static regex")]
    });
    let t = r[0].replace_all(t, "$1");
    let t = r[1].replace_all(&t, "");
    let t = r[2].replace_all(&t, "$1");
    let t = r[3].replace_all(&t, " ").trim().to_string();
    if t.chars().count() <= n {
        return t;
    }
    let head = cut(&t, n);
    match head.rsplit_once(' ') {
        Some((a, _)) => format!("{a} \u{2026}"),
        None => format!("{head} \u{2026}"),
    }
}

fn opt_int(v: &Value) -> Value {
    match int(v) {
        Some(i) => json!(i),
        None => Value::Null,
    }
}

/// REST `pulls/N/files` entries as [{path, add, rem, status, hunks, ctx, head}]: counts, where the changes are, the first lines.
pub fn view_files(rest: &[Value]) -> Vec<Value> {
    static R: OnceLock<[Regex; 2]> = OnceLock::new();
    let r = R.get_or_init(|| [Regex::new(r"^@@[^@]*@@\s*").expect("static regex"), Regex::new(r"^[+ -]\s*(//|#\s*$|\.\.|<!--|$|-->|\*|/\*)").expect("static regex")]);
    let mut out = vec![];
    for f in rest {
        let Value::String(path) = get(f, "filename") else { continue };
        let patch = s(get(f, "patch"));
        let lines: Vec<&str> = patch.lines().collect();
        let hunks: Vec<String> = lines.iter().filter(|l| l.starts_with("@@")).map(|l| r[0].replace(l, "").trim().to_string()).collect();
        let body: Vec<&str> = lines.iter().filter(|l| !l.starts_with("@@")).cloned().collect();
        let status = s(get(f, "status"));
        let mut k = 0usize;
        if status == "added" {
            while k < body.len() && r[1].is_match(body[k]) {
                k += 1;
            }
        } else {
            // "" is in "+-" for Python, so an empty line counts as a changed line here too
            // fallback: no changed line means the first line, as Python `next(..., 0)`
            let at = body.iter().position(|l| l.is_empty() || l.starts_with('+') || l.starts_with('-')).unwrap_or(0);
            k = at.saturating_sub(1);
        }
        out.push(json!({"path": path, "add": opt_int(get(f, "additions")), "rem": opt_int(get(f, "deletions")), "status": status,
            "hunks": if patch.is_empty() { Value::Null } else { json!(hunks.len()) },
            "ctx": hunks.iter().filter(|h| !h.is_empty()).take(3).map(|h| cut(h, 80)).collect::<Vec<_>>(),
            "head": body.iter().skip(k).take(6).map(|l| cut(l, 100)).collect::<Vec<_>>()}));
    }
    out
}

fn parents(c: &Value) -> i64 {
    match int(get(get(c, "parents"), "totalCount")) {
        Some(n) if n != 0 => n,
        _ => 1,
    }
}

fn close_fold(revs: &mut Vec<Value>, fold: &[&Value], ci: Option<Map<String, Value>>, old_ci: &HashMap<String, Value>, names: &HashMap<String, Value>) {
    let last = *fold.last().expect("a fold is closed only when it holds a commit");
    let own: Vec<&&Value> = fold.iter().filter(|c| parents(c) < 2).collect();
    let one = own.len() == 1;
    let sum = |k: &str| -> Value {
        let v: Vec<Option<i64>> = own.iter().map(|c| int(get(c, k))).collect();
        if !own.is_empty() && v.iter().all(Option::is_some) {
            json!(v.iter().map(|x| x.expect("checked")).sum::<i64>())
        } else {
            Value::Null
        }
    };
    let nf = if one { opt_int(get(own[0], "changedFilesIfAvailable")) } else { Value::Null };
    let oid = s(get(last, "oid")).to_string();
    let ci_v = match ci {
        Some(c) => Value::Object(c),
        None => match old_ci.get(&oid) {
            Some(c) => c.clone(),
            None => Value::Null,
        },
    };
    let bad = match names.get(&oid) {
        Some(b) => b.clone(),
        None => Value::Null,
    };
    revs.push(json!({"oid": get(last, "oid"), "t": gh_ts(get(last, "committedDate")) as i64,
        "subjects": fold.iter().map(|c| json!(s(get(c, "messageHeadline")))).collect::<Vec<_>>(), "merge": parents(last) > 1,
        "nfiles": nf, "add": sum("additions"), "rem": sum("deletions"), "ci": ci_v, "bad": bad}));
}

/// Commit nodes (oldest first) as pushes. GitHub records no pushes, so a push is a commit that CI ran on; commits without checks fold
/// into the next such commit; when no commit has checks, each commit (past 12 commits, each commit day) is one push.
pub fn view_pushes(commits: &[&Value], tail: &[&Value], old: &Value) -> Vec<Value> {
    let mut old_ci: HashMap<String, Value> = HashMap::new();
    for r in list(old) {
        let ci = get(r, "ci");
        if r.is_object() && ci_ok(ci) && int(get(ci, "pend")) == Some(0) {
            old_ci.insert(s(get(r, "oid")).to_string(), ci.clone());
        }
    }
    let mut names: HashMap<String, Value> = HashMap::new();
    for n in tail {
        let c = get(n, "commit");
        let mut bad: Vec<Value> = vec![];
        for x in list(get(get(get(c, "statusCheckRollup"), "contexts"), "nodes")) {
            let name = if s(get(x, "__typename")) == "CheckRun" && FAIL.contains(&s(get(x, "conclusion"))) {
                get(x, "name")
            } else if s(get(x, "__typename")) == "StatusContext" && FAIL.contains(&s(get(x, "state"))) {
                get(x, "context")
            } else {
                continue;
            };
            if truthy(name) {
                bad.push(name.clone());
            }
        }
        names.insert(s(get(c, "oid")).to_string(), Value::Array(bad));
    }
    let mut revs: Vec<Value> = vec![];
    let mut fold: Vec<&Value> = vec![];
    for node in commits {
        let c = get(node, "commit");
        fold.push(c);
        let ci = ci_counts(get(c, "statusCheckRollup"));
        if ci.is_some() {
            close_fold(&mut revs, &fold, ci, &old_ci, &names);
            fold.clear();
        }
    }
    if !fold.is_empty() && revs.is_empty() {
        let day = |c: &Value| cut(s(get(c, "committedDate")), 10);
        let mut groups: Vec<Vec<&Value>> = fold.iter().map(|c| vec![*c]).collect();
        if groups.len() > 12 {
            groups = vec![];
            for c in &fold {
                match groups.last_mut() {
                    Some(g) if day(g[g.len() - 1]) == day(c) => g.push(c),
                    _ => groups.push(vec![c]),
                }
            }
        }
        for g in groups {
            close_fold(&mut revs, &g, None, &old_ci, &names);
        }
        fold.clear();
    }
    if !fold.is_empty() {
        close_fold(&mut revs, &fold, None, &old_ci, &names);
    }
    revs
}

fn human(a: &Value) -> bool {
    !login(a).ends_with("[bot]") && s(get(a, "__typename")) != "Bot"
}

fn who_of(a: &Value) -> &str {
    match login(a) {
        "" => "deleted account",
        x => x,
    }
}

/// People's activity on the pull request, oldest first: a review (with its comments on the code), a reviewer's comment, mine.
/// Bots and my own reviews are left out; `open` = a thread not resolved, or a comment I have not followed with one of mine.
pub fn view_marks(pr: &Value, me: &str) -> Vec<Value> {
    let threads = nodes(get(pr, "reviewThreads"));
    let mut by_review: HashMap<String, Vec<Value>> = HashMap::new();
    for t in &threads {
        let cs = nodes(get(t, "comments"));
        let ours = cs.iter().any(|c| login(get(c, "author")) == me);
        for c in &cs {
            let rid = get(get(c, "pullRequestReview"), "databaseId");
            if rid.is_null() {
                continue;
            }
            let line = match get(t, "line") {
                l if truthy(l) => l,
                _ => get(t, "originalLine"),
            };
            let where_ = format!("{}{}", s(get(t, "path")), if truthy(line) { format!(":{}", py_id(line)) } else { String::new() });
            let key = rid.to_string();
            by_review.entry(key).or_default().push(json!({"where": where_, "text": clean(s(get(c, "body")), 160),
                "ids": cs.iter().filter_map(|x| int(get(x, "databaseId"))).collect::<Vec<_>>(),
                "reply": truthy(get(c, "replyTo")), "resolved": truthy(get(t, "isResolved")), "ours": ours}));
        }
    }
    let reviews = nodes(get(pr, "reviews"));
    let shown: Vec<String> = reviews.iter()
        .filter(|r| human(get(r, "author")) && who_of(get(r, "author")) != me && s(get(r, "state")) != "PENDING")
        .map(|r| get(r, "databaseId").to_string()).collect();
    let mut open_by: HashMap<String, i64> = HashMap::new();
    for t in &threads {
        if !truthy(get(t, "isResolved")) {
            let rid = nodes(get(t, "comments")).into_iter().map(|c| get(get(c, "pullRequestReview"), "databaseId"))
                .find(|x| !x.is_null() && shown.contains(&x.to_string()));
            if let Some(rid) = rid {
                *open_by.entry(rid.to_string()).or_insert(0) += 1;
            }
        }
    }
    let comments = nodes(get(pr, "comments"));
    let mut mine_t: Vec<f64> = comments.iter().filter(|c| !me.is_empty() && login(get(c, "author")) == me).map(|c| gh_ts(get(c, "createdAt"))).collect();
    mine_t.sort_by(f64::total_cmp);
    let mut marks: Vec<(i64, String, Map<String, Value>)> = vec![];
    for c in &comments {
        let (who, t) = (who_of(get(c, "author")), gh_ts(get(c, "createdAt")));
        if !human(get(c, "author")) {
            continue;
        }
        let id = format!("c{}", py_id(get(c, "databaseId")));
        let mut m = Map::new();
        if who == me {
            m.extend([("kind".into(), json!("ours")), ("who".into(), json!("you")), ("open".into(), json!(false))]);
        } else {
            m.extend([("kind".into(), json!("comment")), ("who".into(), json!(who)), ("open".into(), json!(!mine_t.iter().any(|x| *x > t)))]);
        }
        m.insert("t".into(), json!(t as i64));
        m.insert("text".into(), json!(clean(s(get(c, "body")), 260)));
        marks.push((t as i64, id, m));
    }
    for r in &reviews {
        let who = who_of(get(r, "author"));
        if !human(get(r, "author")) || who == me || s(get(r, "state")) == "PENDING" {
            continue;
        }
        let key = get(r, "databaseId").to_string();
        let items = match by_review.get(&key) {
            Some(i) => i.clone(),
            // fallback: a review key with no items has none, as Python's dict get
            None => vec![],
        };
        let open_n = match open_by.get(&key) {
            Some(n) => *n,
            // fallback: a review key with no open count has zero, as Python's dict get
            None => 0,
        };
        let all_reply = !items.is_empty() && items.iter().all(|i| i["reply"] == json!(true));
        let kind = if all_reply && s(get(r, "body")).trim().is_empty() { "reply" } else { "review" };
        let t = gh_ts(get(r, "submittedAt")) as i64;
        let mut m = Map::new();
        m.extend([("kind".into(), json!(kind)), ("t".into(), json!(t)), ("who".into(), json!(who)), ("text".into(), json!(clean(s(get(r, "body")), 260))),
            ("items".into(), Value::Array(items)), ("open".into(), json!(open_n > 0)), ("open_n".into(), json!(open_n))]);
        marks.push((t, format!("r{}", py_id(get(r, "databaseId"))), m));
    }
    marks.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"^[cr][0-9]+$").expect("static regex"));
    let mut seen: Vec<String> = vec![];
    let mut out = vec![];
    for (j, (_, id, mut m)) in marks.into_iter().enumerate() {
        let id = if !re.is_match(&id) || seen.contains(&id) { format!("{}x{j}", &id[..1]) } else { id };
        seen.push(id.clone());
        m.insert("id".into(), json!(id));
        out.push(Value::Object(m));
    }
    out
}

/// True only when the data shows no checks at all: every commit was listed with a check rollup holding zero checks, none cut off.
pub fn view_no_ci(pr: &Value) -> bool {
    let commits = get(pr, "commits");
    let ns = nodes(commits);
    if ns.is_empty() || int(get(commits, "totalCount")).is_some_and(|t| t as usize > ns.len()) {
        return false;
    }
    ns.iter().all(|n| {
        let c = get(n, "commit");
        obj(c).contains_key("statusCheckRollup") && ci_counts(get(c, "statusCheckRollup")).is_none()
    })
}

/// The picture of one pull request from the GraphQL answer and the REST files pages. Err when GitHub has no such pull request.
pub fn view_build(data: &Value, me: &str, rest_files: &[Value], now: f64, old: &Value) -> Result<Value, String> {
    let pr = get(get(data, "repository"), "pullRequest");
    if !truthy(pr) {
        return Err("pull request not found".into());
    }
    let th = get(pr, "reviewThreads");
    let threads = nodes(th);
    let commits = get(pr, "commits");
    let cnodes = nodes(commits);
    let files = view_files(rest_files);
    let tail_nodes = nodes(get(pr, "tail"));
    let total = int(get(commits, "totalCount"));
    let th_total = int(get(th, "totalCount"));
    let head_t = cnodes.iter().map(|n| gh_ts(get(get(n, "commit"), "committedDate"))).fold(0.0, f64::max);
    Ok(json!({"title": s(get(pr, "title")).trim(), "state": s(get(pr, "state")).to_lowercase(), "draft": truthy(get(pr, "isDraft")),
        "stamp": format!("{}.{}", gh_ts(get(pr, "updatedAt")) as i64, cut(s(get(pr, "headRefOid")), 7)), "t": now as i64,
        "added": opt_int(get(pr, "additions")), "removed": opt_int(get(pr, "deletions")),
        "files_total": match int(get(pr, "changedFiles")) { Some(n) => json!(n), None => json!(files.len()) }, "files": files,
        "revs": view_pushes(&cnodes, &tail_nodes, get(old, "revs")),
        "pushes_cut": total.is_some_and(|t| t as usize > cnodes.len()),
        "commits_total": match total { Some(t) => json!(t), None => Value::Null },
        "marks": view_marks(pr, me), "no_ci": view_no_ci(pr), "head_t": head_t as i64,
        "threads": match th_total { Some(t) => json!(t), None => json!(threads.len()) },
        "open_threads": if th_total.is_some_and(|t| t as usize > threads.len()) { Value::Null } else { json!(threads.iter().filter(|t| !truthy(get(t, "isResolved"))).count()) },
        "pending": null}))
}

/// A cached picture of the shape the watcher and the page read: the stamp it answered and lists of dicts for files, pushes, marks.
pub fn view_ok(v: &Value) -> bool {
    let lists = ["files", "revs", "marks"].iter().all(|k| match get(v, k) {
        Value::Array(a) => a.iter().all(Value::is_object),
        _ => false,
    });
    v.is_object() && matches!(get(v, "asked"), Value::String(_)) && lists
        && list(get(v, "files")).iter().all(|f| matches!(get(f, "path"), Value::String(_)))
        && list(get(v, "revs")).iter().all(|r| matches!(get(r, "oid"), Value::String(_)) && num(get(r, "t")).is_some())
}
