//! `job tell NAME TEXT`: queues a message for the dashboard (`web::tell`) and waits for its outcome. The sender is `JOB_BY` if set,
//! else the name `job run --by` would default to; no option names another.

use super::args::Parsed;
use super::ctx::{who_am_i, Ctx, Fail, Res};
use crate::web::tell::{outcome, queue, wait, Outcome};

pub fn cmd_tell(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let fail = |m: String| Fail::Msg(format!("job tell: {m}"));
    let (to, text) = (p.pos[0].clone(), p.pos[1..].join(" "));
    let wait = wait().map_err(fail)?;
    let (id, path) = queue(ctx.state.dir(), &who_am_i(None), &to, &text).map_err(fail)?;
    if p.flag("no_wait") {
        println!("{id} {}", path.display());
        return Ok(0);
    }
    match outcome(&path, wait).map_err(fail)? {
        Outcome::Sent(title) => {
            println!("sent to {}", title.unwrap_or(to)); // fallback: the name asked for, if the server wrote no title
            Ok(0)
        }
        Outcome::Failed(why) => Err(fail(format!("not sent: {why}"))),
        Outcome::Pending(line) => Err(Fail::Msg(line)),
    }
}
