//! `job command propose|ls|dismiss`. No command runs a card: only the dashboard's own page does.

use super::{Ask, CardError, More, Place, Store, When};
use crate::cli::args::{parse, Parsed, Spec, Stop, COMMAND_DISMISS, COMMAND_LS, COMMAND_PROPOSE};
use crate::cli::ctx::{who_am_i, Ctx, Fail, Res};
use crate::cli::help::help;
use crate::core::when;
use serde_json::Value;

fn parsed(spec: &'static Spec, rest: &[String]) -> Res<Option<Parsed>> {
    match parse(spec, rest, 0) {
        Ok(p) => Ok(Some(p)),
        Err(Stop::Help(t)) => {
            print!("{t}");
            Ok(None)
        }
        Err(Stop::Usage(t)) => {
            eprint!("{t}");
            Err(Fail::Code(2))
        }
    }
}

fn fail(e: CardError) -> Fail {
    eprintln!("job command: {e}");
    Fail::Code(1)
}

fn line(r: &Value) -> String {
    let s = |k: &str| r[k].as_str().unwrap_or(""); // fallback: a card that has not ended has no result
    let end = if s("result").is_empty() { String::new() } else { format!("  {}", s("result")) };
    let kind = if r["kind"] == "paste" { format!("paste in {}", s("place")) } else { s("dir").to_string() };
    let wait = if s("when").is_empty() { String::new() } else { format!("  (waits for {}{})", s("when"), if r["armed"].is_object() { ", tapped" } else { "" }) };
    let frozen = if r["frozen"] == true { if r["frozen_armed"].is_object() { "  FROZEN, armed" } else { "  FROZEN" } } else { "" };
    format!("{}  {:9} {}  [{kind}] {}{frozen}{wait}{end}", s("id"), s("status"), s("title"), s("text").replace('\n', " ; "))
}

pub fn cmd_command(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let store = Store::of(ctx);
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("job command: name one of propose, ls, dismiss");
        return Err(Fail::Code(2));
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" => print!("{}", help("command").expect("help text")),
        "propose" => {
            let Some(p) = parsed(&COMMAND_PROPOSE, rest)? else { return Ok(0) };
            let need = |k: &str| p.val(k).ok_or_else(|| fail(CardError::new(400, format!("--{k} is required"))));
            let dir = match p.val("dir") {
                Some(d) => d.into(),
                None => std::env::current_dir().map_err(|e| Fail::Msg(format!("job command: no current folder: {e}")))?,
            };
            let cmd = p.pos.strip_prefix(&["--".to_string()][..]).unwrap_or(&p.pos); // fallback: the parser may already have dropped the --
            let session = crate::core::config::real_env("CLAUDE_CODE_SESSION_ID").filter(|s| !s.is_empty());
            let by = who_am_i(p.val("by"));
            let paste = match (p.flag("paste"), p.val("where")) {
                (true, Some(w)) => Some(Place::parse(w).map_err(fail)?),
                (false, None) => None,
                _ => return Err(fail(CardError::new(400, "--paste and --where go together: --paste --where windows-admin|wsl-sudo"))),
            };
            let more = More { risk: p.val("risk").unwrap_or(""), when: When::parse(p.val("when").unwrap_or("")).map_err(fail)?, paste }; // fallback: an option left out is empty: no risk line, no condition
            let back = if paste.is_some() { p.val("back").unwrap_or("") } else { need("back")? }; // fallback: a paste-only card may leave --back out
            let r = store.propose_with(&Ask { title: need("title")?, why: need("why")?, back, by: &by, session: session.as_deref(), dir: &dir, cmd }, &more, when::now()).map_err(fail)?;
            println!("{}", line(&r));
            if paste.is_some() {
                println!("Nothing has run, and the dashboard never runs this one. The user copies it from the dashboard's At the desk view, pastes it and taps \"I ran it\"; you are then told.");
                return Ok(0);
            }
            match r["effect"]["files"].as_u64() {
                Some(n) => println!("would delete {n} files, {}", super::run::size(r["effect"]["bytes"].as_u64().expect("a deletion has a size"))),
                None => {
                    if let Some(to) = r["to"].as_str().filter(|t| !t.is_empty()) {
                        println!("pushes to {to}");
                    }
                    // fallback: a deletion of files has no such lines
                    for d in r["does"].as_array().into_iter().flatten() {
                        println!("  {}", d.as_str().expect("each line is text"));
                    }
                }
            }
            if r["frozen"] == true {
                // fallback: a frozen card always lists its folders; an empty list prints no lines
                for f in r["folders"].as_array().into_iter().flatten() {
                    println!("FROZEN folder {}: {} files, {}", f["path"].as_str().expect("a folder has a path"), f["files"], super::run::size(f["bytes"].as_u64().expect("a folder has a size")));
                }
                println!("Nothing has run. The user arms it, then taps \"Delete from frozen folder\" on the dashboard's At the desk view; you then get its result.");
                return Ok(0);
            }
            if r["when"].as_str().is_some_and(|w| !w.is_empty()) {
                println!("It waits for {}: the user's tap while jobs run makes it run by itself once none does.", r["when"].as_str().expect("checked"));
            }
            println!("Nothing has run. The user runs it with Run on the dashboard's At the desk view; you then get its result.");
        }
        "ls" => {
            if parsed(&COMMAND_LS, rest)?.is_none() {
                return Ok(0);
            }
            for r in store.records(when::now()).map_err(fail)? {
                println!("{}", line(&r));
            }
        }
        "dismiss" => {
            let Some(p) = parsed(&COMMAND_DISMISS, rest)? else { return Ok(0) };
            println!("{}", line(&store.dismiss(p.id(), when::now()).map_err(fail)?));
        }
        other => {
            eprintln!("job command: no `{other}`: name one of propose, ls, dismiss");
            return Err(Fail::Code(2));
        }
    }
    Ok(0)
}
