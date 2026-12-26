//! `job sealed status DIR`: whether a scoring run has scored against a folder of held-out data (`run/sealstat.rs`).

use super::args::{parse, Stop, SEALED_STATUS};
use super::ctx::{Fail, Res};
use super::help;
use super::register::sealed_dir;
use crate::core::when;
use crate::run::sealstat::{self, Status};

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job sealed: {m}"))
}

pub fn cmd_sealed(args: &[String]) -> Res<i32> {
    let text = help::help("sealed").expect("sealed has a help text");
    match args.first().map(String::as_str) {
        Some("status") => {}
        Some("-h" | "--help") => {
            print!("{text}");
            return Ok(0);
        }
        _ => {
            eprint!("{}\njob sealed: error: choose status\n", text.split("\n\n").next().expect("a split has a first piece"));
            return Err(Fail::Code(2));
        }
    }
    let p = match parse(&SEALED_STATUS, &args[1..], 0) {
        Ok(p) => p,
        Err(Stop::Help(t)) => {
            print!("{t}");
            return Ok(0);
        }
        Err(Stop::Usage(t)) => {
            eprint!("{t}");
            return Err(Fail::Code(2));
        }
    };
    let cwd = std::env::current_dir().map_err(|e| fail(format!("cannot read the current folder: {e}")))?;
    let dir = sealed_dir(&cwd, p.id()).map_err(fail)?;
    match sealstat::status(&dir)? {
        Status::Unopened => println!("unopened"),
        Status::Scored(e) => {
            let at = when::format_in(e.time, &when::local_zone(), "%Y-%m-%d %H:%M")?;
            let code = match (&e.commit, e.dirty) {
                (None, _) => "no commit".to_string(),
                // fallback: a hash shorter than seven characters is shown whole
                (Some(c), dirty) => format!("commit {}{}", c.get(..7).unwrap_or(c), match dirty {
                    Some(true) => " + changes",
                    Some(false) => "",
                    None => " (changes unknown)",
                }),
            };
            println!("scored by {} at {at}, {code}", e.job);
        }
    }
    Ok(0)
}
