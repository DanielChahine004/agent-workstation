//! `job wait-item add|set|done`: a session's way to put something on the user's "Waiting on you" list (`core/waititem.rs`).

use crate::core::session::SessionId;
use super::args::{parse, Stop, WAIT_ITEM_ADD, WAIT_ITEM_DONE, WAIT_ITEM_SET};
use super::ctx::{Fail, Res};
use super::help;
use super::step::{aside_change, aside_said, project};
use crate::core::waititem::{self, Item, Kind};

fn fail(m: impl std::fmt::Display) -> Fail {
    Fail::Msg(format!("job wait-item: {m}"))
}

pub fn cmd_wait_item(args: &[String]) -> Res<i32> {
    let spec = match args.first().map(String::as_str) {
        Some("add") => &WAIT_ITEM_ADD,
        Some("done") => &WAIT_ITEM_DONE,
        Some("set") => &WAIT_ITEM_SET,
        Some("-h" | "--help") => {
            print!("{}", help::help("wait-item").expect("wait-item has a help text"));
            return Ok(0);
        }
        _ => {
            eprint!("{}\njob wait-item: error: choose add, set or done\n", help::help("wait-item").expect("wait-item has a help text").split("\n\n").next().expect("a split has a first piece"));
            return Err(Fail::Code(2));
        }
    };
    let p = match parse(spec, &args[1..], 0) {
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
    let dir = project(&p).map_err(|e| match e {
        Fail::Msg(m) => Fail::Msg(m.replacen("job step:", "job wait-item:", 1)),
        other => other,
    })?;
    if spec.cmd == "wait-item done" {
        waititem::done(&dir, p.id()).map_err(fail)?;
        println!("done {}", p.id());
        return Ok(0);
    }
    if spec.cmd == "wait-item set" {
        let change = aside_change(&p).map_err(fail)?.ok_or_else(|| fail("nothing to change"))?;
        let a = waititem::set_aside(&dir, p.id(), change, crate::core::when::now()).map_err(fail)?;
        println!("{}", aside_said(p.id(), &a));
        return Ok(0);
    }
    let (Some(kind), Some(title)) = (p.val("kind"), p.val("title")) else { return Err(fail("add needs --kind and --title")) };
    if !dir.join("correspondence.md").is_file() {
        return Err(fail(format!("{} has no correspondence.md, so the dashboard would never show the item", dir.display())));
    }
    let t = crate::core::when::now();
    let id = match p.val("id") {
        Some(i) => i.to_string(),
        None => {
            let mut b = [0u8; 4];
            crate::core::random::fill(&mut b).map_err(fail)?;
            b.iter().map(|x| format!("{x:02x}")).collect()
        }
    };
    let item = Item { id: id.clone(), kind: Kind::parse(kind).map_err(fail)?, title: title.to_string(), url: p.val("url").map(String::from), file: p.val("file").map(String::from), reaches_others: p.flag("reaches_others"), t, aside: None, filed_by: SessionId::calling() };
    waititem::add(&dir, item).map_err(fail)?;
    println!("added {id}");
    Ok(0)
}
