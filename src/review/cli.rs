//! `job review ls|show|check|go|outcome`: what the agent that writes the review files and acts on the go uses. No command here
//! writes a decision or a go: only the dashboard page's own tap does.

use super::store::{Outcome, Store};
use super::ReviewError;
use crate::cli::ctx::{Ctx, Fail, Res};
use crate::cli::help::help;
use crate::core::when;

fn fail(e: ReviewError) -> Fail {
    eprintln!("job review: {e}");
    Fail::Code(1)
}

fn usage(what: &str) -> Fail {
    eprintln!("job review: {what}\n{}", help("review").expect("help text"));
    Fail::Code(2)
}

fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).expect("JSON serialises")
}

pub fn cmd_review(ctx: &Ctx, args: &[String]) -> Res<i32> {
    let store = Store::of(ctx);
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => return Err(usage("name one of ls, show, check, go, outcome")),
        ["-h" | "--help", ..] => print!("{}", help("review").expect("help text")),
        ["ls"] => {
            if !store.configured() {
                eprintln!("job review: no review folder is configured: set `review_dir` (JOB_REVIEW_DIR)");
                return Err(Fail::Code(1));
            }
            let list = store.list().map_err(fail)?;
            for f in list["files"].as_array().expect("the list holds its files") {
                let s = |k: &str| f[k].as_str().expect("a listed file has this text");
                if f["ok"] == true {
                    println!("{}  {}/{} decided, {} sent back, go: {}  {}{}", s("name"), f["decided"], f["items"], f["sent_back"], s("go"), s("title"), if f["example"] == true { "  (example: never sent)" } else { "" });
                } else {
                    println!("{}  refused: {}", s("name"), s("refused"));
                }
            }
        }
        ["show", name] => println!("{}", pretty(&store.view(name).map_err(fail)?)),
        ["check", path] => {
            let p = std::path::Path::new(path);
            let file = p.file_name().and_then(|n| n.to_str()).ok_or_else(|| Fail::Msg(format!("job review: {path} names no file")))?;
            let bytes = std::fs::read(p).map_err(|e| Fail::Msg(format!("job review: cannot read {path}: {e}")))?;
            match super::parse(file, &bytes) {
                Ok(r) => println!("ok: {} items{}", r.items.len(), if r.example { " (example: never sent)" } else { "" }),
                Err(why) => {
                    eprintln!("job review: {file} is refused: {why}");
                    return Err(Fail::Code(1));
                }
            }
        }
        ["go", name] => match store.sent(name).map_err(fail)? {
            Ok(go) => println!("{}", pretty(&go)),
            Err(why) => {
                eprintln!("job review: nothing to act on: {why}");
                return Err(Fail::Code(1));
            }
        },
        ["outcome", name, n, "done", link] => {
            let n = n.parse::<usize>().map_err(|_| usage("N is the action's number in `job review go`"))?;
            let void = store.outcome(name, n, Outcome::Done { link: link.to_string(), t: when::now() }).map_err(fail)?;
            println!("action {n}: done");
            stop_if_void(void);
        }
        ["outcome", name, n, "failed", reason @ ..] if !reason.is_empty() => {
            let n = n.parse::<usize>().map_err(|_| usage("N is the action's number in `job review go`"))?;
            let void = store.outcome(name, n, Outcome::Failed { reason: reason.join(" "), t: when::now() }).map_err(fail)?;
            println!("action {n}: failed");
            stop_if_void(void);
        }
        _ => return Err(usage("the arguments fit no form")),
    }
    Ok(0)
}

/// After an outcome is written: tell the agent when the go it acted under is void by now.
fn stop_if_void(void: Option<String>) {
    if let Some(why) = void {
        eprintln!("job review: recorded, but the go is void now ({why}): act on nothing more under it");
    }
}
