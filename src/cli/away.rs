//! `job away on|off|status|report`: the user's one switch for loops on every project, and what was decided meanwhile.

use super::ctx::{Fail, Res};
use super::loops::block_cap;
use crate::core::away::{away_set, local_civil, local_epoch};
use crate::core::config::{real_env, Config};
use crate::core::session::SessionId;
use crate::core::{tree, when};
use crate::loops::{self, away, Loop, Loops};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const HELP: &str = include_str!("../../assets/help/away.txt");
const PASSES: u32 = 40;
const MIN_FOR_S: f64 = 3600.0;
const MAX_FOR_S: f64 = 7.0 * 86400.0;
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
    if !(MIN_FOR_S..=MAX_FOR_S).contains(&s) {
        return Err(bad());
    }
    Ok(s)
}

fn only_the_user() -> Res<()> {
    if SessionId::calling().is_some() || real_env("CLAUDECODE").is_some() {
        return Err(fail("refused: this runs inside an agent session; only the user switches away"));
    }
    Ok(())
}

fn at(t: f64) -> Res<String> {
    Ok(when::format_in(t, &when::local_zone(), "%a %d %b %H:%M")?)
}

/// The project folders: the direct subfolders of the project roots, hidden and `_` ones left out.
fn folders(cfg: &Config) -> Res<Vec<(String, PathBuf)>> {
    let mut out = vec![];
    for root in &cfg.project_roots {
        let cannot = |e: std::io::Error| fail(format!("cannot list {}: {e}", root.display()));
        for entry in std::fs::read_dir(root).map_err(cannot)? {
            let path = entry.map_err(cannot)?.path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| fail(format!("{} has no name", path.display())))?;
            if path.is_dir() && !name.starts_with(['.', '_']) {
                let dir = std::fs::canonicalize(&path).map_err(|e| fail(format!("cannot resolve {}: {e}", path.display())))?;
                out.push((name, dir));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn on(cfg: &Config, args: &[String]) -> Res<i32> {
    only_the_user()?;
    let [flag, value] = args else { return usage() };
    if flag != "--for" {
        return usage();
    }
    let secs = span(value)?;
    let now = when::now();
    away::end_due(cfg, now).map_err(fail)?;
    let (mut chosen, mut skipped) = (BTreeMap::new(), vec![]);
    for (name, dir) in folders(cfg)? {
        match loops::objective(&dir) {
            Err(why) => skipped.push((name, why)),
            Ok(_) if chosen.contains_key(&name) => skipped.push((name, format!("{} has the name of another project", dir.display()))),
            Ok(_) => {
                chosen.insert(name, dir);
            }
        }
    }
    if chosen.is_empty() {
        return Err(fail("no project has a full Objective: nothing is switched on"));
    }
    let until = now + secs;
    let day = away::day_of(now).map_err(fail)?;
    let back = local_civil(until)?.strftime("%Y-%m-%d %H:%M").to_string();
    let switched = loops::change(cfg, |l: &mut Loops| {
        if l.away.as_ref().is_some_and(|s| !s.ended) {
            return Err("away is on already: `job away off` first".into());
        }
        let mut switched = vec![];
        for (name, dir) in &chosen {
            if let Some(other) = l.projects.get(name).filter(|x| x.active(now) && x.dir != *dir) {
                skipped.push((name.clone(), format!("a loop of this name is on for {}", other.dir.display())));
                continue;
            }
            let new = Loop { dir: dir.clone(), on: true, since: now, until, passes: PASSES, used: 0, by: None, sessions: Default::default(), day: Some(day.clone()) };
            l.projects.insert(name.clone(), new);
            switched.push(name.clone());
        }
        // the away file is written last, under the lock: if it cannot be, no loop is saved as on
        let body = json!({"on": true, "return": back, "note": "job away"});
        let (code, why) = away_set(&cfg.away_file, body.as_object().expect("built as an object"), now);
        if code != 200 {
            return Err(why);
        }
        l.away = Some(away::Span { since: now, until, switched: switched.clone(), ended: false });
        Ok(switched)
    })
    .map_err(fail)?;
    println!("away until {}; {PASSES} passes per project per day (a day ends at local midnight); at most {} stand-in calls a day", at(until)?, cfg.loop_day_calls);
    for name in &switched {
        println!("on: {name}");
    }
    for (name, why) in &skipped {
        println!("skipped: {name}: {why}");
    }
    if !cfg.loop_concerns.as_ref().is_some_and(|c| c.is_file()) {
        eprintln!("job away: warning: `loop.concerns` is not set or its file is missing: the stand-in will answer nothing");
    }
    if let Err(why) = block_cap(PASSES) {
        eprintln!("job away: warning: {why}: Claude Code may end a looped turn before the loop does");
    }
    Ok(0)
}

fn off(cfg: &Config) -> Res<i32> {
    only_the_user()?;
    let now = when::now();
    away::end_due(cfg, now).map_err(fail)?;
    let off = loops::change(cfg, |l: &mut Loops| {
        let span = l.away.as_mut().ok_or("away was never switched on")?;
        let mut off = vec![];
        for name in &span.switched {
            // a loop the user has switched on anew since (`job loop on`) has no day, and stays
            if let Some(x) = l.projects.get_mut(name).filter(|x| x.on && x.day.is_some()) {
                x.on = false;
                off.push(name.clone());
            }
        }
        if !span.ended {
            away::end(cfg, span, now)?;
        }
        let body = json!({"on": false});
        let (code, why) = away_set(&cfg.away_file, body.as_object().expect("built as an object"), now);
        if code != 200 {
            return Err(why);
        }
        Ok(off)
    })
    .map_err(fail)?;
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
    let used = away::calls(cfg).map_err(fail)?.get(&today).copied().unwrap_or(0); // fallback: a day with no entry had no call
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

/// A project's records, oldest first; a line that is no record is an error naming the file and line.
fn read(path: &Path) -> Res<Vec<Value>> {
    let text = std::fs::read_to_string(path).map_err(|e| fail(format!("cannot read {}: {e}", path.display())))?;
    let mut out = vec![];
    for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let bad = |why: String| fail(format!("{} line {}: {why}", path.display(), i + 1));
        let r: Value = serde_json::from_str(line).map_err(|e| bad(e.to_string()))?;
        if !r["time"].is_number() || !r["outcome"].is_string() {
            return Err(bad("the record has no `time` or no `outcome`".into()));
        }
        out.push(r);
    }
    Ok(out)
}

#[derive(Default)]
struct Count {
    decisions: usize,
    parked: usize,
    seconds: f64,
}

impl std::ops::AddAssign<&Count> for Count {
    fn add_assign(&mut self, o: &Count) {
        self.decisions += o.decisions;
        self.parked += o.parked;
        self.seconds += o.seconds;
    }
}

fn decided(r: &Value) -> bool {
    matches!(r["outcome"].as_str(), Some("answered" | "approved" | "declined"))
}

/// What the tree says now of the step a record decided.
fn step_now(dir: Option<&Path>, id: &str) -> Res<String> {
    let Some(dir) = dir else { return Ok(format!("step {id}: the project folder is not found")) };
    let t = tree::load(dir).map_err(|e| fail(format!("{}: {e}", dir.join(tree::FILE).display())))?;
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

/// The times of the hook runs; a damaged line is an error naming the file and line.
fn beats(cfg: &Config) -> Res<Vec<f64>> {
    let path = away::activity_file(cfg);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(fail(format!("cannot read {}: {e}", path.display()))),
    };
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| serde_json::from_str::<Value>(l).ok().and_then(|v| v["time"].as_f64()).ok_or_else(|| fail(format!("{} line {}: no `time`", path.display(), i + 1))))
        .collect()
}

fn report(cfg: &Config, args: &[String]) -> Res<i32> {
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
        _ => return usage(),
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
    let known = folders(cfg)?;
    let mut total = Count::default();
    let mut open_total = 0;
    let mut pages = String::new();
    let mut seen = beats(cfg)?;
    for name in &projects {
        let records = read(&folder.join(format!("{name}.jsonl")))?;
        let records = loops::web::with_overrules(cfg, name, records).map_err(fail)?;
        // the end of a span is written later, by whoever looks: it is no sign that a session ran
        seen.extend(records.iter().filter(|r| r["kind"] != away::KIND).filter_map(|r| r["time"].as_f64()));
        let dir = all.projects.get(name).map(|l| l.dir.clone()).or_else(|| known.iter().find(|(n, _)| n == name).map(|(_, d)| d.clone()));
        let mut days: BTreeMap<String, (Count, String)> = BTreeMap::new();
        // the questions of one call share its seconds: counted once
        let mut timed = BTreeSet::new();
        for r in &records {
            let t = r["time"].as_f64().expect("checked on reading");
            if t < since || r["outcome"] == loops::ask::UNCLEAR {
                continue;
            }
            let (count, lines) = days.entry(away::day_of(t).map_err(fail)?).or_default();
            let time = when::format_in(t, &when::local_zone(), "%H:%M")?;
            if r["kind"] == away::KIND {
                *lines += &format!("  {time} {}\n", short(&r["outcome"], 40));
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
                *lines += &format!("    {}\n", step_now(dir.as_deref(), id)?);
            }
            if !r["overruled"].is_null() {
                *lines += &format!("    overruled {}\n", short(&r["overruled"], 160));
            }
        }
        if days.is_empty() {
            continue;
        }
        let open: Vec<(f64, String)> = match &dir {
            // the page's own rule of what is still open: not overruled or replied to since
            Some(d) => loops::web::decisions(cfg, name, d).map_err(fail)?.iter().filter(|x| x["parked"] == true && x["overruled"].is_null())
                .filter_map(|x| x["time"].as_f64().map(|t| (t, format!("{} ({})", short(&x["question"], 120), short(&x["why"], 120))))).collect(),
            None => records.iter().filter(|r| !decided(r) && r["kind"] != away::KIND && r["outcome"] != loops::ask::UNCLEAR && r["overruled"].is_null())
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
    println!("Away report {from} (days end at local midnight)");
    println!("TOTAL: {} decisions, {} parked ({open_total} open), {:.0} model s", total.decisions, total.parked, total.seconds);
    let first = away::day_of(since).map_err(fail)?;
    for (day, n) in away::calls(cfg).map_err(fail)?.iter().filter(|(d, _)| **d >= first) {
        println!("{day}: stand-in calls {n} of {}", cfg.loop_day_calls);
    }
    if let Some(s) = all.away.as_ref().filter(|s| s.ended) {
        println!("away ended {}", at(s.until)?);
    }
    if let Some(s) = &all.away {
        for (a, b) in gaps(seen, s.since.max(since), s.until.min(now)) {
            println!("Nothing ran from {} to {} ({:.0} h): no session was active; this is not 'nothing needed deciding'", at(a)?, at(b)?, (b - a) / 3600.0);
        }
    }
    print!("{pages}");
    Ok(0)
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
