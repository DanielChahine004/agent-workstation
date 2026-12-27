//! `job loop on|off|status|log|rest|hook`: the user's switch for loops, and the two Claude Code hooks (`src/loops`).

use super::ctx::{Fail, Res};
use crate::core::config::{real_env, state_dir_of_unreadable, Config};
use crate::core::{fallback, when};
use crate::loops::{self, Loop, Rest};
use crate::run::ptable;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: job loop on PROJECT... [--for 8h] [--passes 40]
       job loop off PROJECT... | --all
       job loop status [--json]
       job loop log PROJECT [-n N] [--json]
       job loop rest [--user-said] --why TEXT
                                (run by a session: nothing useful is left; --user-said: the user told it to stop
                                 or wait, and the dashboard does not wake it)
       job loop approve STEP_ID [--project DIR]   (run by a looped session: the stand-in approves a planned step)
       job loop hook stop|ask        (Claude Code hooks, JSON on stdin)
";
const DEFAULT_FOR_S: f64 = 8.0 * 3600.0;
const MAX_FOR_S: f64 = 24.0 * 3600.0;
const DEFAULT_PASSES: u32 = 40;
const MAX_PASSES: u32 = 200;
/// Set for the stand-in's own `claude` run: both hooks then do nothing.
pub const STANDIN_ENV: &str = "JOB_LOOP_STANDIN";

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job loop: {m}"))
}

fn usage() -> Res<i32> {
    eprint!("{USAGE}");
    Err(Fail::Code(2))
}

/// The options of one command: flags, `--name value` pairs and the other words.
#[derive(Default)]
struct Opts {
    words: Vec<String>,
    values: std::collections::HashMap<&'static str, String>,
    flags: Vec<&'static str>,
}

fn opts(args: &[String], valued: &[&'static str], flags: &[&'static str]) -> Res<Opts> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(f) = flags.iter().find(|f| **f == a) {
            o.flags.push(f);
        } else if let Some(v) = valued.iter().find(|v| **v == a) {
            o.values.insert(v, it.next().ok_or_else(|| fail(format!("{a} needs a value")))?.clone());
        } else if a.starts_with('-') {
            return Err(fail(format!("unknown option {a}")));
        } else {
            o.words.push(a.clone());
        }
    }
    Ok(o)
}

/// A folder, or a name under the configured roots, as `(name, folder)`.
fn resolve(cfg: &Config, p: &str) -> Res<(String, PathBuf)> {
    let found = std::iter::once(PathBuf::from(p)).chain(cfg.project_roots.iter().map(|r| r.join(p))).find(|d| d.is_dir());
    let roots: Vec<String> = cfg.project_roots.iter().map(|r| r.display().to_string()).collect();
    let dir = found.ok_or_else(|| fail(format!("no project folder {p:?} (looked here and under {})", roots.join(", "))))?;
    let dir = std::fs::canonicalize(&dir).map_err(|e| fail(format!("cannot resolve {}: {e}", dir.display())))?;
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| fail(format!("{} has no folder name", dir.display())))?;
    Ok((name, dir))
}

/// A Claude program by its command line: its own name, its versioned binary, or the script node runs.
fn is_claude(args: &[String]) -> bool {
    let program = args.first().is_some_and(|a| a.rsplit('/').next() == Some("claude") || a.contains("/ccd-cli/") || a.contains("/claude/versions/"));
    program || args.iter().take(3).any(|a| a.contains("/claude-code/"))
}

/// True when a process above this one is Claude: an emptied environment does not make a session the user.
pub(super) fn claude_above() -> Res<Option<(i32, String)>> {
    let all = ptable::snapshot()?;
    let mut pid = i32::try_from(std::process::id()).map_err(|e| fail(format!("process id: {e}")))?;
    for _ in 0..all.len() {
        let Some(parent) = all.iter().find(|p| p.pid == pid).map(|p| p.ppid).filter(|p| *p > 1) else { return Ok(None) };
        pid = parent;
        if let Some(a) = ptable::cmdline(pid)?.filter(|a| is_claude(a)) {
            return Ok(Some((pid, a.first().cloned().unwrap_or_default()))); // fallback: a claude found by a later argument has a first
        }
    }
    Ok(None)
}

/// Who switched from the command line: the session id if any and the program above this command.
pub(super) fn cli_who() -> serde_json::Value {
    let parent = || -> Result<String, String> {
        let all = ptable::snapshot().map_err(|e| e.to_string())?;
        let me = i32::try_from(std::process::id()).map_err(|e| e.to_string())?;
        let above = all.iter().find(|p| p.pid == me).map(|p| p.ppid).ok_or("this process is not in the process table")?;
        let line = ptable::cmdline(above).map_err(|e| e.to_string())?.ok_or("the parent has no command line")?;
        line.first().map(|a| format!("{a} (pid {above})")).ok_or_else(|| "the parent's command line is empty".to_string())
    };
    // fallback: the record says the parent is unknown and why; the use is logged
    let parent = parent().unwrap_or_else(|why| {
        crate::core::fallback::used("switch parent", &why, "unknown");
        format!("unknown: {why}")
    });
    serde_json::json!({"how": "cli", "session": real_env("CLAUDE_CODE_SESSION_ID"), "parent": parent})
}

/// The last part of a project word: the name a loop is stored under.
fn name_of(word: &str) -> Res<String> {
    Path::new(word).file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| fail(format!("bad project {word:?}")))
}

/// `90m`, `8h` in seconds, above 0 and at most 24h.
fn span(text: &str) -> Res<f64> {
    let bad = || fail(format!("--for {text:?}: write minutes or hours, like 90m or 8h"));
    let (num, mult) = match (text.strip_suffix('h'), text.strip_suffix('m')) {
        (Some(n), _) => (n, 3600.0),
        (_, Some(n)) => (n, 60.0),
        _ => return Err(bad()),
    };
    let s = num.parse::<f64>().map_err(|_| bad())? * mult;
    if !(s > 0.0 && s <= MAX_FOR_S) {
        return Err(fail(format!("--for {text:?}: a loop ends after more than 0 and at most 24h")));
    }
    Ok(s)
}

fn on(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &["--for", "--passes"], &[])?;
    if o.words.is_empty() {
        return usage();
    }
    // fallback: no --for means the default 8h of the spec
    let secs = o.values.get("--for").map(|t| span(t)).transpose()?.unwrap_or(DEFAULT_FOR_S);
    let passes = match o.values.get("--passes") {
        Some(t) => match t.parse::<u32>() {
            Ok(n) if n > 0 && n <= MAX_PASSES => n,
            _ => return Err(fail(format!("--passes {t:?}: a whole number from 1 to {MAX_PASSES}"))),
        },
        None => DEFAULT_PASSES,
    };
    // every project is checked before any is switched on
    let mut chosen = vec![];
    for p in &o.words {
        let (name, dir) = resolve(cfg, p)?;
        loops::objective(&dir).map_err(|e| fail(format!("{name} refused: {e}")))?;
        chosen.push((name, dir));
    }
    let now = when::now();
    // a Claude session may switch a loop on only for a project that is not its own and has none on: it extends nothing
    let session = real_env("CLAUDE_CODE_SESSION_ID").filter(|s| !s.is_empty());
    let by = session.clone().or_else(|| real_env("CLAUDECODE").map(|_| "a session".to_string()));
    if session.is_none() && claude_above()?.is_some() {
        return Err(fail("refused: a claude process is above this command and the environment names no session; only the user can"));
    }
    if by.is_some() {
        let here = std::env::current_dir().map_err(|e| fail(format!("cannot read the current folder: {e}")))?;
        let dirs: Vec<(&str, &Path)> = chosen.iter().map(|(n, d)| (n.as_str(), d.as_path())).collect();
        let named = loops::claims(cfg, &home()?, &dirs, now);
        for (name, dir) in &chosen {
            let claimed = session.as_ref().and_then(|s| named.get(s)).is_some_and(|p| p.contains(name));
            if claimed || loops::inside(&here, dir).map_err(fail)? {
                return Err(fail(format!("{name} refused: a session cannot switch on the loop of its own project; only the user can")));
            }
        }
    }
    loops::change(cfg, |l| {
        for (name, dir) in &chosen {
            if by.is_some() && l.projects.get(name).is_some_and(|x| x.active(now)) {
                return Err(format!("{name} refused: its loop is on, and a session cannot change or extend it"));
            }
            if let Some(other) = l.projects.get(name).filter(|x| x.active(now) && x.dir != *dir) {
                return Err(format!("a loop named {name} is on for {}", other.dir.display()));
            }
            l.projects.insert(name.clone(), Loop { dir: dir.clone(), on: true, since: now, until: now + secs, passes, used: 0, by: by.clone(), sessions: Default::default(), day: None });
        }
        Ok(())
    })
    .map_err(fail)?;
    for (name, _) in &chosen {
        loops::away::switched(cfg, &format!("loop {name}"), true, Some(now + secs), &cli_who(), now).map_err(fail)?;
    }
    let until = when::format_in(now + secs, &when::local_zone(), "%a %H:%M")?;
    for (name, _) in &chosen {
        println!("loop on: {name} until {until}, {passes} passes");
    }
    match &cfg.loop_concerns {
        Some(c) if c.is_file() => {}
        Some(c) => eprintln!("job loop: warning: the concerns file {} is missing: the stand-in will answer nothing", c.display()),
        None => eprintln!("job loop: warning: `loop.concerns` is not set in the config: the stand-in will answer nothing"),
    }
    if let Err(why) = block_cap(passes) {
        eprintln!("job loop: warning: {why}: Claude Code may end a looped turn before the loop does");
    }
    Ok(0)
}

/// Claude Code ends a turn after this many Stop blocks in a row unless `env` of its settings.json raises it.
pub(super) fn block_cap(passes: u32) -> Result<(), String> {
    const KEY: &str = "CLAUDE_CODE_STOP_HOOK_BLOCK_CAP";
    let dir = match real_env("CLAUDE_CONFIG_DIR") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(real_env("HOME").ok_or("HOME is not set")?).join(".claude"),
    };
    let path = dir.join("settings.json");
    let need = passes + 5;
    let want = format!("set \"env\": {{\"{KEY}\": \"{need}\"}} or more in {}", path.display());
    let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {} ({e}); {want}", path.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not JSON ({e}); {want}", path.display()))?;
    match v["env"][KEY].as_str().map(str::parse::<u32>) {
        Some(Ok(cap)) if cap >= need => Ok(()),
        Some(Ok(cap)) => Err(format!("{KEY} is {cap}, below {need}; {want}")),
        _ => Err(format!("{KEY} is not set; {want}")),
    }
}

fn off(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &[], &["--all"])?;
    let all = o.flags.contains(&"--all");
    if all != o.words.is_empty() {
        return usage();
    }
    // a damaged loops.json stops every other command: `--all` moves it away, which switches every loop off
    if let Err(why) = loops::load(cfg) {
        if !all {
            return Err(fail(format!("{why}; `job loop off --all` sets it aside")));
        }
        let aside = loops::set_aside(cfg).map_err(fail)?;
        println!("loop off: {why}; it is set aside as {}; no loop is on", aside.display());
        return Ok(0);
    }
    let names = loops::change(cfg, |l| {
        let mut names: Vec<String> = if all { l.projects.keys().cloned().collect() } else { vec![] };
        for word in &o.words {
            // a path means that folder; a bare word means the loop of that name
            let found = if word.contains('/') || word == "." || word == ".." {
                let dir = std::fs::canonicalize(word).map_err(|e| format!("cannot resolve {word}: {e}"))?;
                l.projects.iter().find(|(_, x)| x.dir == dir).map(|(n, _)| n.clone())
            } else {
                l.projects.contains_key(word).then(|| word.clone())
            };
            names.push(found.ok_or_else(|| format!("no loop for {word}"))?);
        }
        for n in &names {
            l.projects.get_mut(n).expect("found above").on = false;
        }
        Ok(names)
    })
    .map_err(fail)?;
    for name in &names {
        loops::away::switched(cfg, &format!("loop {name}"), false, None, &cli_who(), when::now()).map_err(fail)?;
    }
    println!("loop off: {}", if names.is_empty() { "nothing was on".to_string() } else { names.join(", ") });
    Ok(0)
}

fn status(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &[], &["--json"])?;
    let loops = loops::load(cfg).map_err(fail)?;
    let now = when::now();
    let mut out = vec![];
    for (name, l) in &loops.projects {
        let recs = loops::records(cfg, name).map_err(fail)?;
        let since: Vec<&Value> = recs.iter().filter(|r| r["time"].as_f64().is_some_and(|t| t >= l.since) && r["outcome"] != loops::ask::UNCLEAR && r["kind"] != loops::away::KIND).collect();
        let decisions = since.iter().filter(|r| r["outcome"] == "answered" || r["outcome"] == "approved").count();
        let rest = |id: &str| loops.rests.get(id).filter(|r| r.at >= l.since).map(|r| r.why.clone());
        let sessions: Vec<Value> = l.sessions.iter().map(|(id, s)| json!({"id": id, "passes": s.passes, "resting": rest(id), "waits": s.waits})).collect();
        out.push(json!({"project": name, "dir": l.dir, "on": l.active(now), "until": l.until, "passes": l.passes, "used": l.used,
                        "sessions": sessions, "decisions": decisions, "parked": since.len() - decisions}));
    }
    // sessions that several projects name, one of them with a loop on: the loop neither answers nor keeps them
    let active: Vec<(&str, &Path)> = loops.projects.iter().filter(|(_, l)| l.active(now)).map(|(n, l)| (n.as_str(), l.dir.as_path())).collect();
    let clashes: Vec<Value> = loops::claims(cfg, &home()?, &active, now)
        .into_iter()
        .filter(|(_, p)| p.len() > 1 && p.iter().any(|n| active.iter().any(|(a, _)| a == n)))
        .map(|(s, p)| json!({"session": s, "projects": p}))
        .collect();
    if o.flags.contains(&"--json") {
        println!("{}", json!({"projects": out, "clashes": clashes}));
        return Ok(0);
    }
    if out.is_empty() {
        println!("no loop was ever switched on");
    }
    for c in &clashes {
        println!("session {} is claimed by the correspondence.md of {}: the loop neither answers nor keeps it", text(&c["session"]), text(&c["projects"]));
    }
    for p in &out {
        let until = when::format_in(p["until"].as_f64().ok_or_else(|| fail("a loop has no end time"))?, &when::local_zone(), "%a %H:%M")?;
        let state = if p["on"] == true { format!("on until {until}") } else { "off".to_string() };
        println!("{}: {state}; passes {} of {}; decisions {}; parked {}", text(&p["project"]), p["used"], p["passes"], p["decisions"], p["parked"]);
        for s in p["sessions"].as_array().expect("built above as a list") {
            let resting = if s["resting"].is_null() { String::new() } else { format!("; resting: {}", text(&s["resting"])) };
            println!("  session {}: {} passes{resting}", text(&s["id"]), s["passes"]);
            for w in s["waits"].as_array().expect("built above as a list") {
                let since = w["since"].as_f64().ok_or_else(|| fail("a wait has no start time"))?;
                println!("    waits for {} since {}", text(&w["what"]), when::format_in(since, &when::local_zone(), "%a %H:%M")?);
            }
        }
    }
    Ok(0)
}

/// A field of a record as one line; a field the record does not have prints as nothing.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn log(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &["-n"], &["--json"])?;
    let [project] = o.words.as_slice() else { return usage() };
    let n = o.values.get("-n").map(|t| t.parse::<usize>().map_err(|_| fail(format!("-n {t:?}: a whole number")))).transpose()?;
    let name = name_of(project)?;
    let mut recs = loops::records(cfg, &name).and_then(|r| loops::web::with_overrules(cfg, &name, r)).map_err(fail)?;
    recs.reverse();
    if let Some(n) = n {
        recs.truncate(n);
    }
    if o.flags.contains(&"--json") {
        println!("{}", Value::Array(recs));
        return Ok(0);
    }
    if recs.is_empty() {
        println!("no decisions for {name}");
    }
    for r in &recs {
        let t = when::format_in(r["time"].as_f64().ok_or_else(|| fail("a record has no time"))?, &when::local_zone(), "%d %b %H:%M")?;
        println!("{t}  {}  {}\n  Q: {}", text(&r["outcome"]), text(&r["choice"]), text(&r["question"]));
        for k in ["why", "reason", "serves", "constraints", "evidence", "objection", "reply", "would_change", "undo", "overruled"] {
            if !text(&r[k]).is_empty() {
                println!("  {k}: {}", text(&r[k]));
            }
        }
    }
    Ok(0)
}

/// The id of the session this command runs in.
pub fn session_id(what: &str) -> Res<String> {
    match real_env("CLAUDE_CODE_SESSION_ID") {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(fail(format!("{what} is run by a session: CLAUDE_CODE_SESSION_ID is not set"))),
    }
}

fn rest(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &["--why"], &["--user-said"])?;
    let user = o.flags.contains(&"--user-said");
    let why = match o.values.get("--why") {
        Some(w) if !w.trim().is_empty() => w.clone(),
        _ => return Err(fail("rest needs --why TEXT")),
    };
    let session = session_id("rest")?;
    let now = when::now();
    loops::change(cfg, |l| {
        if !l.projects.values().any(|p| p.active(now)) {
            return Err("no loop is on".into());
        }
        l.rests.insert(session, Rest { at: now, why, spinning: false, user });
        Ok(())
    })
    .map_err(fail)?;
    println!("resting: this session may stop; the next message from the user, or the end of a job it started, ends the rest");
    Ok(0)
}

fn approve(cfg: &Config, args: &[String]) -> Res<i32> {
    let o = opts(args, &["--project"], &[])?;
    let [id] = o.words.as_slice() else { return usage() };
    let here = std::env::current_dir().map_err(|e| fail(format!("cannot read the current folder: {e}")))?;
    let told = loops::approve::approve(cfg, &home()?, &session_id("approve")?, &here, o.values.get("--project").map(Path::new), id).map_err(fail)?;
    println!("{told}");
    Ok(0)
}

fn home() -> Res<PathBuf> {
    real_env("HOME").map(PathBuf::from).ok_or_else(|| fail("HOME is not set"))
}

/// The `ask` hook gives up by itself before Claude Code kills it at its 600 s: a killed hook prints nothing.
const ASK_DEADLINE_S: u64 = 570;

fn hook(args: &[String]) -> Res<i32> {
    let [which] = args else { return usage() };
    if real_env(STANDIN_ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(0);
    }
    let out = match which.as_str() {
        "stop" => stop_hook()?,
        "ask" => ask_hook()?,
        _ => return usage(),
    };
    if let Some(out) = out {
        println!("{out}");
    }
    Ok(0)
}

fn hook_input() -> Result<Value, String> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).map_err(|e| format!("cannot read the hook input: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("the hook input is not JSON: {e}"))
}

/// The config and home of a hook; an away span that ran out is recorded on the way.
fn hook_setup() -> Result<(Config, PathBuf), String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    let home = real_env("HOME").map(PathBuf::from).ok_or("HOME is not set")?;
    // fallback: an end that cannot be recorded is named here and tried again at the next hook or `job away` command; the hook goes on
    if let Err(why) = loops::away::end_due(&cfg, when::now()) {
        eprintln!("job loop: the end of the away span is not recorded: {why}");
    }
    Ok((cfg, home))
}

fn beat(cfg: &Config, home: &Path, input: &Value) {
    if loops::ask::away_now(&cfg.away_file, when::now()) {
        // fallback: a line that cannot be written is named; the hook's own work matters more than the report's heartbeat
        if let Err(why) = loops::away::beat(cfg, home, input) {
            eprintln!("job loop: the activity line is not written: {why}");
        }
    }
}

fn stop_hook() -> Res<Option<Value>> {
    let input = hook_input().map_err(fail)?;
    // a subagent is never looped
    if !input["agent_id"].is_null() {
        return Ok(None);
    }
    let (cfg, home) = hook_setup().map_err(fail)?;
    beat(&cfg, &home, &input);
    loops::stop::stop(&cfg, &home, &input).map_err(fail)
}

fn ask_once(input: &Result<Value, String>) -> Result<Option<Value>, String> {
    let input = input.as_ref().map_err(Clone::clone)?;
    // a subagent is never answered
    if !input["agent_id"].is_null() {
        return Ok(None);
    }
    let (cfg, home) = hook_setup()?;
    beat(&cfg, &home, input);
    loops::ask::ask(&cfg, &home, input)
}

/// While away is on this hook never prints nothing and never fails: the selector would open where nobody answers, so every
/// such path is a park. With away off it is as `ask_once`.
fn ask_hook() -> Res<Option<Value>> {
    let input = hook_input();
    let cfg = Config::load();
    let file = match &cfg {
        Ok(c) => Some(c.away_file.clone()),
        // fallback: with a config that cannot be read the away file is looked for where it is by default
        Err(e) => {
            let default = real_env("JOB_AWAY_FILE").map(PathBuf::from).or_else(|| real_env("HOME").map(|h| PathBuf::from(h).join(".claude/away-mode.md")));
            eprintln!("job loop: {e}; looking for the away file at {default:?}");
            default
        }
    };
    if !file.is_some_and(|f| loops::ask::away_now(&f, when::now())) {
        return ask_once(&input).map_err(fail);
    }
    let deadline = match real_env("JOB_LOOP_ASK_DEADLINE_S") {
        Some(t) => t.parse().map_err(|_| fail(format!("JOB_LOOP_ASK_DEADLINE_S {t:?}: whole seconds")))?,
        None => ASK_DEADLINE_S,
    };
    let state = match &cfg {
        Ok(c) => Some(c.state_dir.clone()),
        // fallback: with a config that cannot be read the park goes to the state folder it still names
        Err(e) => {
            fallback::used("state folder", e.to_string(), "the state folder the unreadable config still names");
            state_dir_of_unreadable(&real_env)
        }
    };
    let (send, recv) = std::sync::mpsc::channel();
    let given = input.clone();
    std::thread::spawn(move || send.send(ask_once(&given)));
    let why = match recv.recv_timeout(std::time::Duration::from_secs(deadline)) {
        // nothing to say is right only where no selector waits: it has its answers already
        Ok(Ok(out)) if out.is_some() || input.as_ref().is_ok_and(|i| i["agent_id"].is_null()) => return Ok(out),
        Ok(Ok(_)) => return Ok(Some(loops::ask::park_away(state.as_deref(), &input, "no loop for this session"))),
        Ok(Err(why)) => why,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => format!("no answer within {deadline} s"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => "the hook crashed (see its error output)".into(),
    };
    Ok(Some(loops::ask::park_away(state.as_deref(), &input, &format!("stand-in failed: {why}"))))
}

pub fn cmd_loop(args: &[String]) -> Res<i32> {
    let Some((sub, more)) = args.split_first() else { return usage() };
    match sub.as_str() {
        "hook" => hook(more),
        "approve" => approve(&Config::load()?, more),
        "on" => on(&Config::load()?, more),
        "off" => off(&Config::load()?, more),
        "status" => status(&Config::load()?, more),
        "log" => log(&Config::load()?, more),
        "rest" => rest(&Config::load()?, more),
        "-h" | "--help" => {
            print!("{USAGE}");
            Ok(0)
        }
        _ => usage(),
    }
}
