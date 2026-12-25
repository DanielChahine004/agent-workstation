//! `job who`: every standing session on the roster, what it is responsible for and its `Now:` line (job.py `who_roster`,
//! `who_rows`, `who_line`, `cmd_who`). Never fails on what it cannot read: that is left out, and the exit status is 0.

use super::docs::{headings, plain_md, Heading};
use super::project::compact_flag;
use super::title::is_retired;
use crate::cli::ctx::{Ctx, Res};
use crate::cli::out::py_json;
use crate::core::when;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

const STALE_S: f64 = 3.0 * 86400.0;
const NOW_OLD_S: f64 = 86400.0;
const COMPACT_SOON: usize = 10;

pub struct RosterRow {
    pub title: String,
    pub responsible: String,
    pub message_when: String,
    /// What the `responsible` cell names in backticks, in order: folders among them place the session (`agents::scan`).
    pub ticked: Vec<String>,
}

/// One row per table row of the roster file. Header, separator and malformed rows are skipped.
pub fn parse_roster(text: &str) -> Vec<RosterRow> {
    let mut rows = vec![];
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('|') {
            continue;
        }
        let cells: Vec<String> = line.trim_matches('|').split('|').map(|c| c.trim().to_string()).collect();
        if cells.len() != 3 || cells[0].is_empty() || cells.concat().chars().all(|c| "-: ".contains(c)) {
            continue;
        }
        if cells[0].to_lowercase().starts_with("session title") {
            continue;
        }
        rows.push(RosterRow { title: plain_md(&cells[0]), responsible: plain_md(&cells[1]), message_when: plain_md(&cells[2]), ticked: cells[1].split('`').skip(1).step_by(2).map(String::from).collect() });
    }
    rows
}

/// `x` cut at a word boundary to at most `n` characters, with an ellipsis if cut.
pub fn clip(x: &str, n: usize) -> String {
    let c: Vec<char> = x.chars().collect();
    if c.len() <= n {
        return x.to_string();
    }
    let mut cut: String = c[..n - 1].iter().collect();
    if c[n - 1] != ' ' {
        if let Some(i) = cut.rfind(' ') {
            cut.truncate(i);
        }
    }
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '.', '-']))
}

/// A session or heading title for comparing, as job.py `who_norm`: lower case, a trailing (WSL) or (Windows) dropped, every run of
/// characters that are not letters or numbers (Python `str.isalnum`, so `\p{L}` and `\p{N}`, not Rust's wider `\w`) turned into one space.
/// The one title normaliser of the dashboard: nudge targets, parking, `job who` and the roster all match through `title_match`.
pub(crate) fn norm(x: &str) -> String {
    static A: OnceLock<Regex> = OnceLock::new();
    static B: OnceLock<Regex> = OnceLock::new();
    // Python's `strip()` and `\s` also count U+001C to U+001F
    let x = x.trim_matches(crate::core::away::py_space);
    let t = A.get_or_init(|| Regex::new(r"(?i)\((wsl|windows)\)[\s\x1c-\x1f]*\z").expect("fixed pattern")).replace(x, "").to_lowercase();
    B.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]+").expect("fixed pattern")).replace_all(&t, " ").trim_matches(' ').to_string()
}

pub fn title_match(a: &str, b: &str) -> bool {
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && !b.is_empty() && (a == b || a.contains(&b) || b.contains(&a))
}

pub fn age(secs: f64) -> String {
    if secs < 90.0 {
        return "just now".into();
    }
    for (n, u) in [(86400.0, "d"), (3600.0, "h"), (60.0, "min")] {
        if secs >= n {
            return format!("{} {u} ago", (secs / n).round_ties_even() as i64);
        }
    }
    unreachable!("90 s or more is at least a minute")
}

/// A live session as the dashboard lists it: `(title, session id, compactions)`.
pub type Live = (String, String, usize);

/// One row per roster entry. A retired session is never a row's session. A heading carrying the id of a dashboard session with the roster title wins; else a heading whose title
/// matches the roster title. Among several, the file changed last.
pub fn rows(roster: &[RosterRow], heads: &[Heading], agents: &[Live], now: f64) -> Vec<Value> {
    let mut out = vec![];
    for r in roster {
        let hsid: Vec<&String> = heads.iter().filter(|h| title_match(&h.title, &r.title)).filter_map(|h| h.sid.as_ref()).collect();
        let live: Vec<&Live> = agents.iter().filter(|ag| !is_retired(&ag.0) && (title_match(&ag.0, &r.title) || hsid.contains(&&ag.1))).collect();
        let sids: Vec<&String> = live.iter().map(|ag| &ag.1).collect();
        let mut hs: Vec<&Heading> = heads.iter().filter(|h| h.sid.as_ref().is_some_and(|s| sids.contains(&s))).collect();
        if hs.is_empty() {
            hs = heads.iter().filter(|h| title_match(&h.title, &r.title)).collect();
        }
        let mut best: Option<&Heading> = None;
        for h in hs {
            if best.is_none_or(|b| h.mtime > b.mtime) {
                best = Some(h);
            }
        }
        let has = best.is_some_and(|h| h.now.is_some());
        // The heading's own session, when it is live, is the row's session: a retired namesake's count must not flag its successor.
        let own: Vec<&&Live> = live.iter().filter(|ag| best.and_then(|h| h.sid.as_ref()) == Some(&ag.1)).collect();
        let counted: Vec<&&Live> = if own.is_empty() { live.iter().collect() } else { own };
        let n = counted.iter().map(|ag| ag.2).max().unwrap_or(0); // fallback: no live session has no compactions
        let mut flags: Vec<String> = vec![];
        if n >= COMPACT_SOON {
            flags.push(format!("{n} compactions: replace {}", compact_flag(n)));
        }
        if !agents.is_empty() && live.is_empty() {
            flags.push("no live session".into());
        }
        if let Some(h) = best.filter(|h| !live.is_empty() && h.now.is_some() && now - h.t > NOW_OLD_S) {
            flags.push(format!("live, Now line {} h old", ((now - h.t) / 3600.0).round_ties_even() as i64));
        }
        let mut names: Vec<&String> = live.iter().map(|ag| &ag.0).collect();
        names.sort();
        names.dedup();
        let cur = if names.len() == 1 { Some(names[0].clone()) } else { None }; // the session's current title in the app, when one session fits
        out.push(json!({"title": cur.unwrap_or_else(|| r.title.clone()), "responsible": r.responsible, "message_when": r.message_when, "roster_title": r.title, // fallback: a roster row with no single live session keeps its roster title, as Python
            "now": best.filter(|_| has).and_then(|h| h.now.clone()), "now_t": best.filter(|_| has).map(|h| h.t),
            "stale": best.is_some_and(|h| has && now - h.t > STALE_S), "source": best.map(|h| h.file.clone()), "flags": flags}));
    }
    out
}

pub fn line(row: &Value, now: f64) -> String {
    let g = |k: &str| row[k].as_str().unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let mut resp = clip(&g("responsible"), 90);
    if !resp.ends_with('…') {
        resp = resp.trim_end_matches('.').to_string();
    }
    let dot = if resp.ends_with('…') { "" } else { "." };
    let mut fl = match row["flags"].as_array().filter(|f| !f.is_empty()) {
        Some(f) => format!(" [{}]", f.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")),
        None => String::new(), // fallback: a row with no flags shows none
    };
    let rt = g("roster_title");
    if !rt.is_empty() && !title_match(&rt, &g("title")) {
        // the roster still lists the session under an older name
        fl = format!(" (roster: {rt}){fl}");
    }
    let Some(n) = row["now"].as_str().filter(|n| !n.is_empty()) else { return format!("- {}{fl}: {resp}{dot} Now: none written", g("title")) };
    let a = age((now - row["now_t"].as_f64().unwrap_or(now)).max(0.0)); // fallback: a Now line has a time; the default is never used
    format!("- {}{fl}: {resp}{dot} Now ({a}{}): {}", g("title"), if row["stale"] == true { ", stale" } else { "" }, clip(n, 160))
}

/// `GET /api/status` on the dashboard at `host:port`, `timeout` at most; the body as JSON, or None when it does not answer.
pub fn ask_status(host: &str, port: u16, timeout: Duration) -> Option<Value> {
    use std::net::{TcpStream, ToSocketAddrs};
    // fallback: Python does the same: a dashboard that does not answer in time is a dashboard that is not there
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&addr, timeout).ok()?; // fallback: a failed exchange means the dashboard is not answering
    s.set_read_timeout(Some(timeout)).ok()?; // fallback: a failed exchange means the dashboard is not answering
    s.set_write_timeout(Some(timeout)).ok()?; // fallback: a failed exchange means the dashboard is not answering
    let req = format!("GET /api/status HTTP/1.1\r\nHost: {host}:{port}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?; // fallback: a failed exchange means the dashboard is not answering
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).ok()?; // fallback: a failed exchange means the dashboard is not answering
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    if !head.lines().next()?.contains(" 200") {
        return None;
    }
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body)? } else { body.to_string() };
    serde_json::from_str(&body).ok() // fallback: an answer that is not JSON means the dashboard is not answering
}

fn dechunk(body: &str) -> Option<String> {
    let (mut out, mut rest) = (String::new(), body);
    loop {
        let (len, after) = rest.split_once("\r\n")?;
        let n = usize::from_str_radix(len.split(';').next()?.trim(), 16).ok()?; // fallback: a chunk size that is not hex means the answer cannot be read
        if n == 0 {
            return Some(out);
        }
        out.push_str(after.get(..n)?);
        rest = after.get(n + 2..)?;
    }
}

/// `[(name, id, compactions)]` from the dashboard, `[]` if it does not answer within `timeout`.
pub fn live_agents(ctx: &Ctx, timeout: Duration) -> Vec<Live> {
    let Some(st) = ask_status(&ctx.cfg.host, ctx.cfg.port, timeout) else { return vec![] }; // fallback: a dashboard that does not answer has no live sessions to list
    st.get("agents").and_then(Value::as_array).into_iter().flatten().filter_map(|a| { // fallback: a status with no agents list has none
        let (n, i) = (a.get("name")?.as_str().filter(|s| !s.is_empty())?, a.get("id")?.as_str().filter(|s| !s.is_empty())?);
        Some((n.to_string(), i.to_string(), a.get("compactions").and_then(Value::as_array).map_or(0, Vec::len))) // fallback: a session with no compactions list counts zero
    }).collect()
}

pub struct WhoArgs<'a> {
    pub roster: Option<&'a str>,
    pub json: bool,
    pub objectives: bool,
}

/// Never fails: whatever cannot be read is left out, and the exit status is 0.
pub fn cmd_who(ctx: &Ctx, a: &WhoArgs) -> Res<i32> {
    let places = crate::agents::project::Places::from_config(&ctx.cfg, &ctx.home);
    let path = a.roster.map_or_else(|| ctx.cfg.roster.clone(), |r| expand_home(r, &ctx.home)); // fallback: no roster option means the configured roster
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            println!("No roster at {} ({}).", path.display(), os_text(&e));
            return Ok(0);
        }
    };
    let roster = parse_roster(&text);
    let now = when::now();
    if a.objectives {
        return Err(crate::cli::ctx::Fail::Msg("job who: --objectives needs the workspaces scan, which the Rust tool does not have yet (stage 5)".into()));
    }
    let heads = headings(&places, ctx.state.dir());
    let rows = rows(&roster, &heads, &live_agents(ctx, Duration::from_secs(1)), now);
    if a.json {
        println!("{}", py_json(&Value::Array(rows), Some(1)));
    } else {
        println!("Agents on this PC (roster: {}; `job who` reprints)", path.display());
        for r in &rows {
            println!("{}", line(r, now));
        }
    }
    Ok(0)
}

fn expand_home(p: &str, home: &Path) -> std::path::PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => p.into(),
    }
}

/// Python's `e.strerror`: the system's text of the error without Rust's `(os error N)` suffix.
fn os_text(e: &std::io::Error) -> String {
    let s = e.to_string();
    s.split(" (os error").next().expect("split yields a piece").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values: job.py `who_norm` run on these inputs (a combining mark and a circled letter are not alphanumeric to Python's
    // `str.isalnum`; a superscript two is; U+001C to U+001F are white space to `strip()` and `\s`).
    #[test]
    fn titles_normalise_as_pythons_who_norm() {
        for (input, want) in [("Foo\u{903}bar (WSL)\x1f", "foo bar"), ("\u{24d0} Rust_workstation\u{b2}", "rust workstation\u{b2}"), ("  X(Windows)\x1c ", "x"), ("\u{3a3}\u{3af}\u{3c3}\u{3c5}\u{3c6}\u{3bf}\u{3c2}-A", "\u{3c3}\u{3af}\u{3c3}\u{3c5}\u{3c6}\u{3bf}\u{3c2} a")] {
            assert_eq!(norm(input), want, "{input:?}");
        }
        assert!(title_match("Rust workstation (WSL)\x1f", "rust-workstation"));
    }

    // Expected values: job.py `who_roster`, `who_rows`, `who_line`, `who_clip`, `who_age` on the same inputs.
    #[test]
    fn roster_tables_and_lines() {
        let text = "# Roster\n\n| Session title | Responsible for | Message when |\n|---|---|---|\n| **PR manager** | Pull requests on [upstream](http://x). | a PR changes |\n| Broken row | only two |\n| Workstation manager | the app | it breaks |\n";
        let r = parse_roster(text);
        assert_eq!(r.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(), ["PR manager", "Workstation manager"]);
        assert_eq!(r[0].responsible, "Pull requests on upstream.");
        let heads = vec![Heading { title: "PR manager".into(), sid: Some("s1".into()), now: Some("watching two PRs".into()), t: 1000.0, file: "/p/correspondence.md".into(), mtime: 1000.0 }];
        let live = vec![("PR manager".to_string(), "s1".to_string(), 11usize)];
        let out = rows(&r, &heads, &live, 1000.0 + 2.0 * 86400.0);
        assert_eq!(line(&out[0], 1000.0 + 2.0 * 86400.0), "- PR manager [11 compactions: replace soon; live, Now line 48 h old]: Pull requests on upstream. Now (2 d ago): watching two PRs");
        assert_eq!(line(&out[1], 1000.0), "- Workstation manager [no live session]: the app. Now: none written");
    }

    // Expected values: the counts typed in below; `COMPACT_SOON` (10) is below 18 and above 1.
    #[test]
    fn a_retired_namesake_does_not_flag_its_successor() {
        let r = parse_roster("| Session title | Responsible for | Message when |\n|---|---|---|\n| Workstation manager | the app | it breaks |\n");
        let head = |sid: Option<&str>| vec![Heading { title: "Workstation manager".into(), sid: sid.map(str::to_string), now: Some("working".into()), t: 1000.0, file: "/p/correspondence.md".into(), mtime: 1000.0 }];
        let live = vec![("Workstation manager".to_string(), "old".to_string(), 18usize), ("Workstation manager".to_string(), "new".to_string(), 1usize)];
        let out = rows(&r, &head(Some("new")), &live, 1000.0);
        assert!(!line(&out[0], 1000.0).contains("compactions"), "{}", line(&out[0], 1000.0));
        let out = rows(&r, &head(None), &live, 1000.0);
        assert!(line(&out[0], 1000.0).contains("18 compactions: replace"), "{}", line(&out[0], 1000.0));
    }

    // Expected values: the counts typed in below; `COMPACT_SOON` (10) is below 11 and above 3.
    #[test]
    fn a_loosely_matching_idle_session_does_not_flag_the_headings_own() {
        let r = parse_roster("| Session title | Responsible for | Message when |\n|---|---|---|\n| Harbour Keeper X | the boats | one leaks |\n");
        let heads = vec![Heading { title: "Harbour Keeper X".into(), sid: Some("a".into()), now: Some("working".into()), t: 1000.0, file: "/p/correspondence.md".into(), mtime: 1000.0 }];
        let live = vec![("Harbour Keeper X".to_string(), "a".to_string(), 3usize), ("HARBOUR KEEPER".to_string(), "b".to_string(), 11usize)];
        let out = rows(&r, &heads, &live, 1000.0);
        assert!(!line(&out[0], 1000.0).contains("compactions"), "{}", line(&out[0], 1000.0));
    }

    #[test]
    fn a_retired_session_is_no_roster_rows_session() {
        let r = parse_roster("| Session title | Responsible for | Message when |\n|---|---|---|\n| Net mender | the nets | one tears |\n");
        let head = vec![Heading { title: "Net mender".into(), sid: Some("old".into()), now: Some("handed over".into()), t: 1000.0, file: "/p/correspondence.md".into(), mtime: 1000.0 }];
        let old = ("Net mender (retired 25 Dec)".to_string(), "old".to_string(), 18usize);
        // alone: the row has no live session, though the heading carries the retired one's id
        let out = rows(&r, &head, std::slice::from_ref(&old), 1000.0);
        assert_eq!(out[0]["title"], "Net mender");
        assert_eq!(out[0]["flags"], json!(["no live session"]));
        // beside its successor: the successor's title, and none of the retired one's compactions
        let out = rows(&r, &head, &[old, ("Net mender".to_string(), "new".to_string(), 1)], 1000.0);
        assert_eq!(out[0]["title"], "Net mender");
        assert_eq!(out[0]["flags"], json!([]));
    }

    #[test]
    fn clip_and_age() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("alpha beta gamma delta", 12), "alpha beta…");
        assert_eq!(age(30.0), "just now");
        assert_eq!(age(7200.0), "2 h ago");
        assert_eq!(age(95.0), "2 min ago");
        assert_eq!(age(3.0 * 86400.0), "3 d ago");
    }
}
