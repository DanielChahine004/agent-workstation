//! `job away on|off|status|report`: the user's one switch for loops on every project, and what was decided meanwhile.

use super::ctx::{Fail, Res};
use super::loops::{block_cap, claude_above, cli_who};
use crate::core::away::{away_set, local_epoch};
use crate::core::config::{real_env, Config};
use crate::core::session::SessionId;
use crate::core::{tree, when};
use crate::loops::{self, away};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HELP: &str = include_str!("../../assets/help/away.txt");
const MIN_FOR_S: f64 = 3600.0;
/// The longest silence of an away span that the report passes over.
const GAP_S: f64 = 3.0 * 3600.0;

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job away: {m}"))
}

fn usage() -> Res<i32> {
    eprint!("{HELP}");
    Err(Fail::Code(2))
}

/// `4d`, `36h` in seconds, from 1h to 7d.
fn span(text: &str) -> Res<f64> {
    let bad = || fail(format!("--for {text:?}: write days or hours from 1h to 7d, like 4d or 36h"));
    let (num, mult) = match (text.strip_suffix('d'), text.strip_suffix('h')) {
        (Some(n), _) => (n, 86400.0),
        (_, Some(n)) => (n, 3600.0),
        _ => return Err(bad()),
    };
    let s = num.parse::<f64>().map_err(|_| bad())? * mult;
    if !(MIN_FOR_S..=away::MAX_FOR_S).contains(&s) {
        return Err(bad());
    }
    Ok(s)
}

fn only_the_user() -> Res<()> {
    let seen = if SessionId::calling().is_some() {
        Some("this runs inside an agent session: CLAUDE_CODE_SESSION_ID is set".to_string())
    } else if real_env("CLAUDECODE").is_some() {
        Some("this runs inside an agent session: CLAUDECODE is set".to_string())
    } else {
        claude_above()?.map(|(pid, program)| format!("a claude process is above this command: pid {pid}, {program}"))
    };
    match seen {
        Some(seen) => Err(fail(format!("refused: {seen}; only the user switches away: run it from a plain terminal, or tap the switch on the dashboard"))),
        None => Ok(()),
    }
}

fn at(t: f64) -> Res<String> {
    Ok(when::format_in(t, &when::local_zone(), "%a %d %b %H:%M")?)
}

fn on(cfg: &Config, args: &[String]) -> Res<i32> {
    only_the_user()?;
    let [flag, value] = args else { return usage() };
    if flag != "--for" {
        return usage();
    }
    let now = when::now();
    let until = now + span(value)?;
    let away::Switched { on: switched, skipped } = away::switch_on(cfg, until, "job away", true, now).map_err(|(_, why)| fail(why))?;
    away::switched(cfg, "away", true, Some(until), &cli_who(), now).map_err(fail)?;
    println!("the dashboard wakes each project's idle sessions within a minute; none are woken while it is not running");
    println!("away until {}; {} passes per project per day (a day ends at local midnight); at most {} stand-in calls a day", at(until)?, away::PASSES, cfg.loop_day_calls);
    for name in &switched {
        println!("on: {name}");
    }
    for (name, why) in &skipped {
        println!("skipped: {name}: {why}");
    }
    if !cfg.loop_concerns.as_ref().is_some_and(|c| c.is_file()) {
        eprintln!("job away: warning: `loop.concerns` is not set or its file is missing: the stand-in will answer nothing");
    }
    if let Err(why) = block_cap(away::PASSES) {
        eprintln!("job away: warning: {why}: Claude Code may end a looped turn before the loop does");
    }
    Ok(0)
}

fn off(cfg: &Config) -> Res<i32> {
    only_the_user()?;
    let now = when::now();
    if loops::load(cfg).map_err(fail)?.away.is_none() {
        return Err(fail("away was never switched on"));
    }
    let off = away::switch_off(cfg, now).map_err(fail)?;
    let body = json!({"on": false});
    let (code, why) = away_set(&cfg.away_file, body.as_object().expect("built as an object"), now);
    if code != 200 {
        return Err(fail(why));
    }
    away::switched(cfg, "away", false, None, &cli_who(), now).map_err(fail)?;
    println!("away off; away file removed; loops off: {}", if off.is_empty() { "none was on".to_string() } else { off.join(", ") });
    Ok(0)
}

fn status(cfg: &Config) -> Res<i32> {
    let now = when::now();
    away::end_due(cfg, now).map_err(fail)?;
    let all = loops::load(cfg).map_err(fail)?;
    let Some(span) = &all.away else {
        println!("away was never switched on");
        return Ok(0);
    };
    if span.ended {
        println!("away ended {}", at(span.until)?);
    } else {
        println!("away until {}", at(span.until)?);
    }
    for name in &span.switched {
        let l = all.projects.get(name).ok_or_else(|| fail(format!("loops.json has no loop for {name}")))?;
        let state = if l.active(now) { format!("on until {}", at(l.until)?) } else { "off".to_string() };
        println!("{name}: {state}; passes {} of {} today", l.used_now(now).map_err(fail)?, l.passes);
    }
    let today = away::day_of(now).map_err(fail)?;
    let (calls, lost) = away::calls_now(cfg, now).map_err(fail)?;
    if let Some(lost) = lost {
        println!("{lost}");
    }
    let used = calls.get(&today).copied().unwrap_or(0); // fallback: a day with no entry had no call
    println!("stand-in calls today: {used} of {}", cfg.loop_day_calls);
    Ok(0)
}

/// A value of a record as one line of at most `n` characters; a field the record does not have is empty.
fn short(v: &Value, n: usize) -> String {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| short(x, n)).collect::<Vec<_>>().join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > n {
        format!("{}...", text.chars().take(n).collect::<String>())
    } else {
        text
    }
}

/// The lines of a JSON-lines file that have a `time`; a line that does not is named in `bad` and stands as null. No file, no lines.
fn read(path: &Path, bad: &mut Vec<String>) -> Vec<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(e) => {
            // fallback: the file is named in the report as unreadable, and counted
            bad.push(format!("cannot read {}: {e}", path.display()));
            return vec![];
        }
    };
    let mut out = vec![];
    for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(r) if r["time"].is_number() => out.push(r),
            said => {
                let why = said.err().map_or_else(|| "it has no `time`".to_string(), |e| e.to_string()); // fallback: a line that parses lacks only its time
                bad.push(format!("{} line {}: {why}", path.display(), i + 1));
                out.push(Value::Null);
            }
        }
    }
    out
}

#[derive(Default)]
struct Count {
    decisions: usize,
    parked: usize,
    /// Questions sent back to be asked in full: neither decided nor parked.
    back: usize,
    seconds: f64,
}

impl std::ops::AddAssign<&Count> for Count {
    fn add_assign(&mut self, o: &Count) {
        self.decisions += o.decisions;
        self.parked += o.parked;
        self.back += o.back;
        self.seconds += o.seconds;
    }
}

fn decided(r: &Value) -> bool {
    matches!(r["outcome"].as_str(), Some("answered" | "approved" | "declined"))
}

/// What the tree says now of the step a record decided.
fn step_now(dir: Option<&Path>, id: &str) -> Result<String, String> {
    let Some(dir) = dir else { return Ok(format!("step {id}: the project folder is not found")) };
    let t = tree::load(dir).map_err(|e| format!("{}: {e}", dir.join(tree::FILE).display()))?;
    Ok(match t.step(id) {
        // fallback: a step with no state or result says so
        Some(s) => format!("step {id} now: {}; result: {}", s.text("state").unwrap_or("-"), s.text("result").map_or_else(|| "none yet".to_string(), |x| short(&json!(x), 120))),
        None => format!("step {id}: no longer in the tree"),
    })
}

/// The stretches of `from..to` longer than [`GAP_S`] in which `seen` has no time.
fn gaps(mut seen: Vec<f64>, from: f64, to: f64) -> Vec<(f64, f64)> {
    seen.retain(|t| *t > from && *t < to);
    seen.sort_by(f64::total_cmp);
    let mut last = from;
    let mut out = vec![];
    for t in seen.into_iter().chain([to]) {
        if t - last > GAP_S {
            out.push((last, t));
        }
        last = t;
    }
    out
}

fn report(cfg: &Config, args: &[String]) -> Res<i32> {
    print!("{}", report_text(cfg, args)?);
    Ok(0)
}

/// One line for each record of a switch, under the line that asks the user to check them.
fn switches(recs: &[Value]) -> Res<String> {
    let mut out = "Switches (check that each is yours)\n".to_string();
    for r in recs.iter().filter(|r| !r.is_null()) {
        let t = r["time"].as_f64().expect("checked on reading");
        out += &format!("  {} {} {}", at(t)?, short(&r["what"], 60), if r["on"] == true { "on" } else { "off" });
        if let Some(u) = r["until"].as_f64() {
            out += &format!(" until {}", at(u)?);
        }
        out += &format!(", by {}", short(&r["how"], 10));
        for key in ["by", "session", "parent", "remote", "forwarded_for", "host", "login", "agent"] {
            if !r[key].is_null() {
                out += &format!("; {key} {}", short(&r[key], 120));
            }
        }
        out += "\n";
    }
    if recs.is_empty() {
        out += "  none recorded\n";
    }
    Ok(out)
}

/// What `job away report` prints.
pub fn report_text(cfg: &Config, args: &[String]) -> Res<String> {
    let now = when::now();
    away::end_due(cfg, now).map_err(fail)?;
    let all = loops::load(cfg).map_err(fail)?;
    let since = match args {
        // fallback: with no away span ever, the report covers every record, as its first line says
        [] => all.away.as_ref().map_or(0.0, |s| s.since),
        [flag, date] if flag == "--since" => {
            let d: jiff::civil::Date = date.parse().map_err(|e| fail(format!("--since {date:?}: write YYYY-MM-DD ({e})")))?;
            local_epoch(d.at(0, 0, 0, 0))?
        }
        _ => return Err(Fail::Code(2)),
    };
    let folder = cfg.state_dir.join("loop_decisions");
    let cannot = |e: std::io::Error| fail(format!("cannot list {}: {e}", folder.display()));
    let mut projects = BTreeSet::new();
    match std::fs::read_dir(&folder) {
        Ok(entries) => {
            for e in entries {
                let path = e.map_err(cannot)?.path();
                if path.extension().is_some_and(|x| x == "jsonl") {
                    projects.insert(path.file_stem().expect("a file with an extension has a stem").to_string_lossy().into_owned());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(cannot(e)),
    }
    let mut bad = vec![];
    // other files that could not be read, which are not records
    let mut broken = BTreeSet::new();
    let beats = read(&away::activity_file(cfg), &mut bad);
    let (wakes, hooks): (Vec<&Value>, Vec<&Value>) = beats.iter().filter(|b| !b.is_null()).partition(|b| b["wake"].is_string());
    projects.remove(away::SWITCHES);
    let switched = read(&folder.join(format!("{}.jsonl", away::SWITCHES)), &mut bad);
    projects.extend(wakes.iter().filter_map(|w| w["project"].as_str().map(String::from)));
    let known = away::folders(cfg).map_err(fail)?;
    let mut total = Count::default();
    let mut open_total = 0;
    let mut pages = String::new();
    let mut seen: Vec<f64> = hooks.iter().filter_map(|b| b["time"].as_f64()).collect();
    for name in &projects {
        let records = read(&folder.join(format!("{name}.jsonl")), &mut bad);
        let records = match loops::web::with_overrules(cfg, name, records.clone()) {
            Ok(r) => r,
            Err(e) => {
                // fallback: the report names the unreadable overrules and shows the records without them
                broken.insert(e);
                records
            }
        };
        // the end of a span is written later, by whoever looks: it is no sign that a session ran
        seen.extend(records.iter().filter(|r| r["kind"] != away::KIND).filter_map(|r| r["time"].as_f64()));
        let dir = all.projects.get(name).map(|l| l.dir.clone()).or_else(|| known.iter().find(|(n, _)| n == name).map(|(_, d)| d.clone()));
        let mut days: BTreeMap<String, (Count, String)> = BTreeMap::new();
        // the questions of one call share its seconds: counted once
        let mut timed = BTreeSet::new();
        for w in wakes.iter().filter(|w| w["project"] == name.as_str()) {
            let t = w["time"].as_f64().expect("checked on reading");
            if t >= since {
                let (_, lines) = days.entry(away::day_of(t).map_err(fail)?).or_default();
                *lines += &format!("  {} woke {}: {}\n", when::format_in(t, &when::local_zone(), "%H:%M")?, short(&w["session"], 8), short(&w["wake"], 120));
            }
        }
        for r in records.iter().filter(|r| !r.is_null()) {
            let t = r["time"].as_f64().expect("checked on reading");
            if t < since {
                continue;
            }
            let (count, lines) = days.entry(away::day_of(t).map_err(fail)?).or_default();
            let time = when::format_in(t, &when::local_zone(), "%H:%M")?;
            if r["kind"] == away::KIND {
                *lines += &format!("  {time} {}\n", short(&r["outcome"], 40));
                continue;
            }
            if r["outcome"] == loops::ask::UNCLEAR {
                count.back += 1;
                *lines += &format!("  {time} {} unclear, sent back to be asked in full: {}\n", short(&r["session"], 8), short(&r["question"], 120));
                continue;
            }
            if timed.insert((t.to_bits(), r["session"].to_string())) {
                count.seconds += r["seconds"].as_f64().unwrap_or(0.0); // fallback: a question put to no model took no model time
            }
            if decided(r) {
                count.decisions += 1;
            } else {
                count.parked += 1;
            }
            let why = if decided(r) { &r["why"] } else { &r["reason"] };
            *lines += &format!("  {time} {} {}: {}\n    -> {}; why: {}\n", short(&r["session"], 8), short(&r["outcome"], 20), short(&r["question"], 120), short(&r["choice"], 60), short(why, 160));
            if let Some(id) = r["step"].as_str() {
                // fallback: the report names the unreadable tree and goes on
                let now = step_now(dir.as_deref(), id).unwrap_or_else(|e| {
                    broken.insert(e);
                    format!("step {id}: the tree cannot be read")
                });
                *lines += &format!("    {now}\n");
            }
            if !r["overruled"].is_null() {
                *lines += &format!("    overruled {}\n", short(&r["overruled"], 160));
            }
        }
        if days.is_empty() {
            continue;
        }
        // the page's own rule of what is still open: not overruled or replied to since
        let listed = dir.as_ref().and_then(|d| match loops::web::decisions_of(cfg, name, d, &records) {
            Ok(x) => Some(x),
            Err(e) => {
                // fallback: the report names what stops the page's rule and lists every park
                broken.insert(e);
                None
            }
        });
        let open: Vec<(f64, String)> = match listed {
            Some(listed) => listed.iter().filter(|x| x["parked"] == true && x["overruled"].is_null())
                .filter_map(|x| x["time"].as_f64().map(|t| (t, format!("{} ({})", short(&x["question"], 120), short(&x["why"], 120))))).collect(),
            None => records.iter().filter(|r| !r.is_null() && !decided(r) && r["kind"] != away::KIND && r["outcome"] != loops::ask::UNCLEAR && r["overruled"].is_null())
                .filter_map(|r| r["time"].as_f64().map(|t| (t, format!("{} ({})", short(&r["question"], 120), short(&r["reason"], 120))))).collect(),
        };
        pages += &format!("\n=== {name} ===\n");
        for (day, (count, lines)) in &days {
            pages += &format!("{day}: {} decisions, {} parked, {:.0} model s\n{lines}", count.decisions, count.parked, count.seconds);
            total += count;
        }
        let open: Vec<&String> = open.iter().filter(|(t, _)| *t >= since).map(|(_, x)| x).collect();
        if !open.is_empty() {
            open_total += open.len();
            pages += "Parked, still open:\n";
            for x in open {
                pages += &format!("  - {x}\n");
            }
        }
    }
    let from = if since > 0.0 { format!("since {}", at(since)?) } else { "of every record".to_string() };
    let mut out = format!("Away report {from} (days end at local midnight)\n");
    out += &switches(&switched)?;
    let mut line = format!("TOTAL: {} decisions, {} parked ({open_total} open), {:.0} model s", total.decisions, total.parked, total.seconds);
    if total.back > 0 {
        line += &format!(", {} sent back unclear", total.back);
    }
    if !bad.is_empty() {
        line += &format!(", {} records unreadable", bad.len());
    }
    out += &format!("{line}\n");
    for why in bad.iter().chain(&broken) {
        out += &format!("unreadable: {why}\n");
    }
    let first = away::day_of(since).map_err(fail)?;
    // fallback: the report says the counts are unreadable and goes on
    let calls = away::calls_now(cfg, now).unwrap_or_else(|e| {
        out += &format!("unreadable: {e}\n");
        Default::default()
    });
    if let Some(lost) = &calls.1 {
        out += &format!("{lost}\n");
    }
    for (day, n) in calls.0.iter().filter(|(d, _)| **d >= first) {
        out += &format!("{day}: stand-in calls {n} of {}\n", cfg.loop_day_calls);
    }
    if let Some(s) = all.away.as_ref().filter(|s| s.ended) {
        out += &format!("away ended {}\n", at(s.until)?);
    }
    if let Some(s) = &all.away {
        for (a, b) in gaps(seen, s.since.max(since), s.until.min(now)) {
            out += &format!("Nothing ran from {} to {} ({:.0} h): no hook ran; this is not 'nothing needed deciding'\n", at(a)?, at(b)?, (b - a) / 3600.0);
        }
    }
    out += &pages;
    Ok(out)
}

pub fn cmd_away(args: &[String]) -> Res<i32> {
    let Some((sub, more)) = args.split_first() else { return usage() };
    match sub.as_str() {
        "-h" | "--help" => {
            print!("{HELP}");
            Ok(0)
        }
        "on" => on(&Config::load()?, more),
        "off" if more.is_empty() => off(&Config::load()?),
        "status" if more.is_empty() => status(&Config::load()?),
        "report" => report(&Config::load()?, more),
        _ => usage(),
    }
}
