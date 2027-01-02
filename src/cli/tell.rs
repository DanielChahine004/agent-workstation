//! `job tell NAME [--also NAME]... TEXT`: queues a message for the dashboard (`web::tell`) and waits for its outcome. The sender is
//! `JOB_BY` if set, else the name `job run --by` would default to, whose `session-` form the
//! dashboard signs with the session's title; no option names another. Earlier messages of this sender that
//! failed unheard are reported first.

use super::args::Parsed;
use super::ctx::{who_am_i, Ctx, Fail, Res};
use crate::web::tell::{outcome, queue_all, unheard, wait, Outcome};
use std::time::Instant;

pub fn cmd_tell(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let fail = |m: String| Fail::Msg(format!("job tell: {m}"));
    let (mut to, text) = (vec![p.pos[0].clone()], p.pos[1..].join(" "));
    to.extend(p.all("also"));
    let wait = wait().map_err(fail)?;
    let from = who_am_i(None);
    for line in unheard(ctx.state.dir(), &from).map_err(fail)? {
        eprintln!("job tell: {line}");
    }
    let queued = queue_all(ctx.state.dir(), &from, &to, &text).map_err(fail)?;
    if p.flag("no_wait") {
        for (id, path) in queued {
            println!("{id} {}", path.display());
        }
        return Ok(0);
    }
    let t0 = Instant::now();
    let mut bad = vec![];
    for (name, (_, path)) in to.into_iter().zip(queued) {
        match outcome(&path, t0, wait).map_err(fail)? {
            Outcome::Sent(title) => println!("sent to {}", title.unwrap_or(name)), // fallback: the name asked for, if the server wrote no title
            Outcome::Failed(why) => bad.push(format!("job tell: not sent: {why}")),
            Outcome::Pending(line) => bad.push(line),
        }
    }
    if bad.is_empty() {
        Ok(0)
    } else {
        Err(Fail::Msg(bad.join("\n")))
    }
}
