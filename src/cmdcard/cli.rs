//! `job command propose|ls|dismiss`. No command runs a card: only the dashboard's own page does.

use super::{Ask, CardError, Store};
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
    format!("{}  {:9} {}  [{}] {}{end}", s("id"), s("status"), s("title"), s("dir"), s("text"))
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
            let r = store.propose(&Ask { title: need("title")?, why: need("why")?, back: need("back")?, by: &by, session: session.as_deref(), dir: &dir, cmd }, when::now()).map_err(fail)?;
            println!("{}", line(&r));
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
            println!("Nothing has run. The user runs it with Run on the dashboard's Map; you then get its result.");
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
