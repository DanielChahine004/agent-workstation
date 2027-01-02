//! Output the way Python prints it: `json.dumps`, the job table, `ls` rows.

use super::ctx::{Ctx, Res};
use super::held::{held_blocked, disk_getter};
use super::status::{fmt_g, project_now, warn_note};
use super::text::{fail_kind, show_on, CHECK_SAID_NO, PASSED_UNEXPECTEDLY, SAID_NO_AS_EXPECTED, SETUP_BROKEN};
use crate::core::record::{JobRecord, JobState, EXPECTED_NO_KEY, EXPECT_FAIL_KEY};
use crate::core::units::{fmt_bytes, fmt_dur};
use crate::core::when;
use serde_json::Value;

fn escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.dumps(v)` (`indent` None: one line with `, ` and `: `) or `json.dumps(v, indent=n)`; non-ASCII is escaped.
pub fn py_json(v: &Value, indent: Option<usize>) -> String {
    fn go(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
        match v {
            Value::Array(a) if a.is_empty() => out.push_str("[]"),
            Value::Object(o) if o.is_empty() => out.push_str("{}"),
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    sep(i, indent, level + 1, out);
                    go(x, indent, level + 1, out);
                }
                close(indent, level, out);
                out.push(']');
            }
            Value::Object(o) => {
                out.push('{');
                for (i, (k, x)) in o.iter().enumerate() {
                    sep(i, indent, level + 1, out);
                    escape(k, out);
                    out.push_str(": ");
                    go(x, indent, level + 1, out);
                }
                close(indent, level, out);
                out.push('}');
            }
            Value::String(s) => escape(s, out),
            other => out.push_str(&other.to_string()),
        }
    }
    fn sep(i: usize, indent: Option<usize>, level: usize, out: &mut String) {
        match indent {
            Some(n) => {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(n * level));
            }
            None => {
                if i > 0 {
                    out.push_str(", ");
                }
            }
        }
    }
    fn close(indent: Option<usize>, level: usize, out: &mut String) {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * level));
        }
    }
    let mut out = String::new();
    go(v, indent, 0, &mut out);
    out
}

/// Characters 0..n of a string, as Python's `s[:n]`.
pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn pad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    format!("{s}{}", " ".repeat(w.saturating_sub(n)))
}

fn rpad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    format!("{}{s}", " ".repeat(w.saturating_sub(n)))
}

pub fn paused_note(j: &JobRecord) -> Option<String> {
    let ap = j.get("auto_paused").filter(|v| !v.is_null() && **v != Value::Bool(false))?;
    if j.state() != "paused" {
        return None;
    }
    // fallback: no reason shows nothing
    let reason = ap.get("reason").and_then(Value::as_str).unwrap_or("");
    let waiting = j.str("wait_note").map(|w| format!("; {w}")).unwrap_or_default(); // fallback: the guard adds this after 5 minutes
    Some(format!("paused by memory guard: {reason}{waiting}"))
}

/// The mark `job ls` puts beside a job that ran over 2 hours with no review.
pub fn unreviewed_note(j: &JobRecord) -> &'static str {
    if j.contains(crate::run::review::UNREVIEWED) {
        "[over 2 h, no review] "
    } else {
        ""
    }
}

/// What a live `--after` job waits for, as the runner stored it.
pub fn after_note(j: &JobRecord) -> Option<&str> {
    j.str("after_wait").filter(|w| !w.is_empty() && j.is_live())
}

/// What `job ls` puts beside a job that waits for its session's cores or for a slot, or that is marked idle.
pub fn queue_notes(j: &JobRecord, now: f64) -> String {
    // fallback: a job that waits for no slot has no note
    let slot = j.str("slot_wait").filter(|w| !w.is_empty() && j.is_live()).map(|w| format!("[waiting: {w}] ")).unwrap_or_default();
    // fallback: a job that waits for no cores has no note
    let cores = j.str(crate::run::owncpu::WAIT_KEY).filter(|w| !w.is_empty() && j.is_live()).map(|w| format!("[waiting: {w}] ")).unwrap_or_default();
    // fallback: a job not marked idle has no note
    let idle = idle_note(j, now).map(|n| format!("[{n}] ")).unwrap_or_default();
    format!("{cores}{slot}{idle}{}", link_note(j))
}

/// What `job ls` says a job waits for: its queue notes, memory, disk space and `--after` jobs.
pub fn wait_notes(j: &JobRecord, now: f64) -> String {
    let mut notes = queue_notes(j, now);
    if let Some(m) = j.str("mem_wait").filter(|m| !m.is_empty()) {
        notes += &format!("[Waiting for memory: {m}] ");
    }
    if let Some(m) = j.str("disk_wait").filter(|m| !m.is_empty()) {
        notes += &format!("[Waiting for disk space: {m}] ");
    }
    if let Some(w) = after_note(j) {
        notes += &format!("[{w}] ");
    }
    notes
}

/// `[link lost since HH:MM, N attempts] ` beside a `link-lost` job (local time).
fn link_note(j: &JobRecord) -> String {
    let Some(link) = j.get(crate::run::linklost::KEY).filter(|_| j.state() == JobState::LinkLost.as_str()) else { return String::new() }; // fallback: no other job has a note
    let at = link["dropped_at"].as_f64().and_then(|t| jiff::Timestamp::from_second(t as i64).ok()); // fallback: an unreadable time shows as `?`
    // fallback: an unreadable time shows as `?`
    let at = at.map_or("?".into(), |t| t.to_zoned(crate::core::when::local_zone()).strftime("%H:%M").to_string());
    format!("[link lost since {at}, {} attempts] ", link["attempts"])
}

/// `idle N min: <what>` of a running job with the runner's idle mark; None otherwise.
pub fn idle_note(j: &JobRecord, now: f64) -> Option<String> {
    let mark = j.get(crate::run::quiet::IDLE_KEY).filter(|_| j.state() == "running")?;
    let since = mark["since"].as_f64()?;
    let on = crate::run::quiet::WaitsOn::parse(mark["waits_on"].as_str()?)?;
    Some(format!("idle {} min: {}", ((now - since) / 60.0).floor() as i64, on.text()))
}

/// What a `--expect-fail` job's end means, when it is one of the two answers to the expectation.
pub fn expect_note(j: &JobRecord) -> Option<&'static str> {
    if j.bool(EXPECTED_NO_KEY) == Some(true) {
        Some(SAID_NO_AS_EXPECTED)
    } else if j.bool(EXPECT_FAIL_KEY) == Some(true) && j.state() == JobState::CheckNo.as_str() && j.i64("exit") == Some(0) {
        Some(PASSED_UNEXPECTEDLY)
    } else {
        None
    }
}

/// The state as `job ls` prints it: a check's no and a broken setup in words (a record from before the `check-no`
/// state, failed by a check's no, too). A check that passed against `--expect-fail` keeps `check-no`: it did not say no.
pub fn state_word(j: &JobRecord) -> String {
    let kind = match j.get("fail_kind") {
        Some(v) => v.as_str().map(String::from),
        None => fail_kind(j.state(), j.str("note"), j.get("exit"), j.str("cmd"), j.bool("check") == Some(true), j.get(crate::core::exit_cause::KEY).is_some()).map(String::from),
    };
    match kind.as_deref() {
        Some("check") if expect_note(j) != Some(PASSED_UNEXPECTEDLY) => CHECK_SAID_NO.into(),
        Some("setup") => SETUP_BROKEN.into(),
        _ => j.state().to_string(),
    }
}

/// The mark `job ls` puts beside a `job run --score` job.
pub fn score_note(j: &JobRecord) -> &'static str {
    if j.bool("score") == Some(true) {
        "[scoring] "
    } else {
        ""
    }
}

fn fmt_progress(pr: Option<&Value>) -> String {
    let Some(p) = pr.and_then(Value::as_object) else { return String::new() }; // fallback: a job with no progress record shows no progress text
    // fallback: a progress record with no fraction shows 0 %
    let frac = p.get("frac").and_then(Value::as_f64).unwrap_or(0.0);
    let total = p.get("total").and_then(Value::as_f64).filter(|t| *t != 0.0);
    let n = match total {
        // fallback: a progress record with no count shows 0
        Some(t) => format!(" {}/{}", fmt_g(p.get("done").and_then(Value::as_f64).unwrap_or(0.0)), fmt_g(t)),
        None => String::new(), // fallback: a progress record without this field shows nothing for it
    };
    let left = match p.get("left").and_then(Value::as_f64).filter(|l| *l != 0.0) {
        Some(l) => format!(" ~{} left", fmt_dur(Some(l))),
        None => String::new(), // fallback: a progress record without this field shows nothing for it
    };
    format!("[{:.0}%{n}{left}] ", (frac * 100.0))
}

/// The STATE column holds its longest words, `check said no`.
const STATE_WIDTH: usize = CHECK_SAID_NO.len();

/// The job table of `job ls` and `job top`.
/// Which columns a job table has: `job top` adds the bytes each job wrote.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Columns {
    List,
    Top,
}

pub fn print_jobs(ctx: &Ctx, jobs: &[JobRecord], columns: Columns) -> Res<()> {
    let written = |cell: String| if columns == Columns::Top { format!("{} ", rpad(&cell, 10)) } else { String::new() };
    println!("{} {} {} {} {} {} {} {}{} GPU  WHY", pad("ID", 17), pad("PROJECT", 18), pad("BY", 20), pad("STATE", STATE_WIDTH), rpad("TIME", 7), rpad("CORES", 5), rpad("MEM", 6), written("WRITTEN".into()), rpad("THR", 3));
    let now = when::now();
    let get = disk_getter(ctx);
    for j in jobs {
        let block: Option<String> = if j.state() == "held" {
            if j.contains("dead_dep") {
                j.str("blocked").filter(|s| !s.is_empty()).or_else(|| j.str("dead_dep").filter(|s| !s.is_empty())).map(String::from)
            } else {
                held_blocked(j, &get)
            }
        } else {
            None
        };
        // fallback: a job with no session name shows ?
        let by = j.str("by_now").filter(|s| !s.is_empty()).or_else(|| j.str("by").filter(|s| !s.is_empty())).unwrap_or("?");
        // fallback: no CPU reading shows -
        let cores = j.f64("cpu_now").map(|c| format!("{:.1}", c / 100.0)).unwrap_or_else(|| "-".into());
        let thr = match j.get("threads") {
            Some(Value::Null) | None => "-".to_string(),
            // fallback: a non-integer value is shown as its JSON text, as Python str()
            Some(v) => v.as_i64().map(|n| n.to_string()).unwrap_or_else(|| v.to_string()),
        };
        let mut notes = score_note(j).to_string();
        if let Some(n) = expect_note(j) {
            notes += &format!("[{n}] ");
        }
        if j.bool("oversub") == Some(true) {
            // fallback: an unknown runnable count shows None, as Python
            notes += &format!("[OVERSUBSCRIBED {} threads] ", j.i64("runnable").map(|n| n.to_string()).unwrap_or_else(|| "None".into()));
        }
        if let Some(n) = warn_note(j, now) {
            notes += &format!("[{n}] ");
        }
        notes += &wait_notes(j, now);
        if let Some(n) = paused_note(j) {
            notes += &format!("[{n}] ");
        }
        notes += unreviewed_note(j);
        if let Some(b) = &block {
            notes += &format!("[Blocked: {b}] ");
        }
        let state = if block.is_some() { "blocked".to_string() } else { state_word(j) };
        println!(
            "{} {} {} {} {} {} {} {}{} {}  {}{}{}",
            pad(j.id(), 17),
            // fallback: a record with no project shows an empty project, as Python
            pad(&clip(j.str("project").unwrap_or(""), 18), 18),
            pad(&clip(by, 20), 20),
            pad(&state, STATE_WIDTH),
            rpad(&fmt_dur(j.f64("elapsed")), 7),
            rpad(&cores, 5),
            rpad(&fmt_bytes(j.f64("mem_now")), 6),
            written(crate::run::diskio::written_cell(j)),
            rpad(&thr, 3),
            if j.bool("gpu") == Some(true) { "yes" } else { "   " },
            notes,
            fmt_progress(j.get("progress")),
            // fallback: a record with no why shows nothing
            clip(j.str("why").unwrap_or(""), 60),
        );
        if let Some(line) = crate::run::notmoved::line(j) {
            println!("{}{line}", " ".repeat(18));
        }
    }
    Ok(())
}

/// One row of `job ls --json`.
pub fn ls_row(ctx: &Ctx, j: &JobRecord) -> Value {
    const FIELDS: [&str; 22] = [
        "id", "name", "project", "state", "why", "cmd", "cwd", "out", "out_exists", "submitted", "started", "ended", "exit", "reason", "log", "start_by", "reboot", "again_of", "mem_wait",
        "blocked", "check", "auto_paused",
    ];
    let mut shown = j.clone();
    show_on(&mut shown); // an --on job's row has the command the user gave
    let mut m = serde_json::Map::new();
    for k in FIELDS {
        // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
        m.insert(k.to_string(), shown.get(k).cloned().unwrap_or(Value::Null));
    }
    // the disk figures, or why there are none, only on a job that has them: never a null or 0 in place of a figure
    use crate::run::diskio::{MISSES_KEY, READ_KEY, SOURCE_KEY, UNMEASURED_KEY, WRITTEN_KEY};
    for k in [WRITTEN_KEY, READ_KEY, SOURCE_KEY, MISSES_KEY, UNMEASURED_KEY] {
        if let Some(v) = shown.get(k) {
            m.insert(k.to_string(), v.clone());
        }
    }
    // an --on job also shows where it ran, which commit and which files came back, a --score job its flag, a job registered with
    // --step its step and that step's label, a --after job what it waits for; other rows keep their keys
    for k in ["on", "code", "fetched", "score", EXPECT_FAIL_KEY, EXPECTED_NO_KEY, "step", "step_short", "after_wait", "disk_wait", crate::run::notmoved::KEY, "slot_ask", "slot_held", "slot_wait", crate::run::owncpu::WAIT_KEY, "idle", crate::run::gpuidle::SHARE_KEY, crate::run::diskfloor::FORCE_KEY, crate::run::review::UNREVIEWED] {
        if let Some(v) = j.get(k) {
            m.insert(k.to_string(), v.clone());
        }
    }
    m.insert("project".into(), Value::String(project_now(ctx, j.str("cwd"), j.str("project"))));
    let out_exists = match j.str("out").filter(|o| !o.is_empty()) {
        Some(o) => Value::Bool(std::path::Path::new(o).exists()),
        None => Value::Null,
    };
    m.insert("out_exists".into(), out_exists);
    m.insert("reboot".into(), Value::Bool(j.get("reboot").is_some_and(|v| !v.is_null() && *v != Value::Bool(false) && v.as_i64() != Some(0) && v.as_str() != Some(""))));
    let fk = fail_kind(j.state(), j.str("note"), j.get("exit"), j.str("cmd"), j.bool("check") == Some(true), j.get(crate::core::exit_cause::KEY).is_some());
    // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));
    m.insert("has_ended".into(), j.has_ended_value());
    let get = disk_getter(ctx);
    let blocked = if j.state() == "held" { held_blocked(j, &get) } else { None };
    // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
    m.insert("blocked".into(), blocked.map(Value::from).unwrap_or(Value::Null));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_as_python() {
        // Values from Python's json.dumps.
        let v = json!({"a": [1, 2.5, null, true], "b": {"c": "é\u{1f600}\"x"}, "e": [], "f": {}});
        assert_eq!(py_json(&v, None), "{\"a\": [1, 2.5, null, true], \"b\": {\"c\": \"\\u00e9\\ud83d\\ude00\\\"x\"}, \"e\": [], \"f\": {}}");
        assert_eq!(py_json(&json!({"a": [1, {"b": 2}], "c": []}), Some(1)), "{\n \"a\": [\n  1,\n  {\n   \"b\": 2\n  }\n ],\n \"c\": []\n}");
    }

    #[test]
    fn the_idle_note_counts_minutes_from_the_mark_and_only_on_a_running_job() {
        let j = |state: &str| JobRecord::parse(&format!(r#"{{"id":"a","state":"{state}","idle":{{"since":1000.0,"waits_on":"lock"}}}}"#)).unwrap();
        // 185 s after: 3 whole minutes
        assert_eq!(idle_note(&j("running"), 1185.0).as_deref(), Some("idle 3 min: lock file"));
        assert_eq!(idle_note(&j("paused"), 1185.0), None);
        assert_eq!(idle_note(&j("done"), 1185.0), None);
        assert_eq!(queue_notes(&JobRecord::parse(r#"{"id":"a","state":"waiting","slot_wait":"build slot, used by x (y)"}"#).unwrap(), 0.0), "[waiting: build slot, used by x (y)] ");
        assert_eq!(queue_notes(&JobRecord::parse(r#"{"id":"a","state":"waiting","cores_wait":"your job x is using 20 cores"}"#).unwrap(), 0.0), "[waiting: your job x is using 20 cores] ");
    }

    #[test]
    fn progress_text() {
        let v = json!({"frac": 0.4615384615, "done": 6.0, "total": 13.0, "left": 125.0});
        assert_eq!(fmt_progress(Some(&v)), "[46% 6/13 ~2m05s left] ");
        assert_eq!(fmt_progress(Some(&json!({"frac": 0.5, "done": null, "total": null, "left": null}))), "[50%] ");
        assert_eq!(fmt_progress(None), "");
    }
}
