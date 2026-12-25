//! `job session propose|ls|dismiss` (job.py `cmd_session`). No command starts a record: only the dashboard server does.

use super::{Store, SgError};
use crate::cli::args::{parse, Parsed, Stop, SESSION_DISMISS, SESSION_LS, SESSION_PROPOSE};
use crate::cli::ctx::{Ctx, Fail, Res};
use crate::cli::help::help;
use crate::core::when;

fn usage_of(cmd: &str) -> String {
    let t = help(cmd).expect("every session command has a help text");
    t.split("\n\n").next().expect("split yields a piece").to_string()
}

/// An argparse-style usage error: the usage, then `job <cmd>: error: <msg>`, exit 2.
fn usage_error(cmd: &str, msg: &str) -> Fail {
    eprint!("{}\njob {cmd}: error: {msg}\n", usage_of(cmd));
    Fail::Code(2)
}

fn parsed(spec: &'static crate::cli::args::Spec, rest: &[String]) -> Res<Option<Parsed>> {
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

pub fn cmd_session(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let places = crate::agents::project::Places::from_config(&ctx.cfg, &ctx.home);
    let paths = crate::web::agents_api::go_paths(ctx, &places);
    let store = Store { paths: &paths };
    let fail = |e: SgError| -> Fail {
        eprintln!("job session: {e}");
        Fail::Code(1)
    };
    let Some(sub) = args.first().map(String::as_str) else {
        eprint!("{}\njob session: error: the following arguments are required: ses\n", usage_of("session"));
        return Err(Fail::Code(2));
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" => {
            print!("{}", help("session").expect("help text"));
            Ok(0)
        }
        "propose" => {
            let Some(p) = parsed(&SESSION_PROPOSE, rest)? else { return Ok(0) };
            let missing: Vec<&str> = [("title", "--title"), ("place", "--place"), ("dir", "--dir"), ("model", "--model")].iter().filter(|(d, _)| p.val(d).is_none()).map(|(_, n)| *n).collect();
            if !missing.is_empty() {
                return Err(usage_error("session propose", &format!("the following arguments are required: {}", missing.join(", "))));
            }
            if p.val("prompt").is_none() && p.val("prompt_file").is_none() {
                return Err(usage_error("session propose", "one of the arguments --prompt --prompt-file is required"));
            }
            let prompt = match p.val("prompt_file") {
                Some(f) => match std::fs::read_to_string(f) {
                    Ok(t) => t,
                    Err(e) => return Err(fail(SgError { code: 400, msg: format!("cannot read {f}: {}", e.to_string().split(" (os error").next().expect("split yields a piece")) })),
                },
                None => p.val("prompt").expect("checked").to_string(),
            };
            let g = |d: &str| p.val(d).expect("checked");
            let r = store.propose(g("title"), g("place"), g("dir"), g("model"), p.val("mode").unwrap_or("auto"), p.val("why").unwrap_or(""), p.val("by").unwrap_or(""), &prompt, when::now()).map_err(fail)?; // fallback: --mode is optional, "auto" by default, as Python
            let s = |k: &str| r[k].as_str().unwrap_or("").to_string(); // fallback: a record field that is not text shows as empty text
            let how = if ctx.cfg.session_needs_go {
                "the user starts it with Go on the dashboard"
            } else {
                // only a record marked here starts by itself: one proposed before this rule still waits for its Go. The dashboard
                // judges the bounds, so a proposal from a session that started by itself is marked too and gets the reason there
                let from_auto = crate::core::config::real_env(super::AUTO_ENV).is_some_and(|v| !v.is_empty());
                store.update(&s("id"), &[("auto", serde_json::Value::Bool(true)), ("from_auto", serde_json::Value::Bool(from_auto))]).map_err(fail)?;
                if from_auto {
                    "the user starts it with Go on the dashboard (this session started by itself)"
                } else {
                    "it starts by itself while the dashboard runs (`job session ls` shows it)"
                }
            };
            println!("{}  ready: {} ({} {}, {}, {}); {how}", s("id"), s("title"), s("place"), s("dir"), s("model"), s("mode"));
            Ok(0)
        }
        "ls" => {
            if parsed(&SESSION_LS, rest)?.is_none() {
                return Ok(0);
            }
            for r in store.records(when::now()).map_err(fail)? {
                let s = |k: &str| r[k].as_str().unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
                println!("{}  {:9} {} ({} {}, {})", s("id"), s("status"), s("title"), s("place"), s("dir"), s("model"));
            }
            Ok(0)
        }
        "dismiss" => {
            let Some(p) = parsed(&SESSION_DISMISS, rest)? else { return Ok(0) };
            let r = store.dismiss(p.id(), when::now()).map_err(fail)?;
            println!("{}  {}", p.id(), r["status"].as_str().unwrap_or("")); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
            Ok(0)
        }
        other => {
            eprint!("{}\njob session: error: argument ses: invalid choice: '{other}' (choose from 'propose', 'ls', 'dismiss')\n", usage_of("session"));
            Err(Fail::Code(2))
        }
    }
}
