//! `job tell NAME TEXT`: queues a message for the dashboard (`web::tell`) and waits for its outcome. The sender is `JOB_BY` if set,
//! else the name `job run --by` would default to; no option names another.

use super::args::Parsed;
use super::ctx::{who_am_i, Ctx, Fail, Res};
use crate::core::state::{create_dir_all, write_atomic, Mode};
use crate::core::{random, when};
use crate::web::tell::{dir, refusal};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// How long the outcome is waited for, unless `JOB_TELL_WAIT_S` says otherwise.
const WAIT_S: u64 = 180;

pub fn cmd_tell(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let fail = |m: String| Fail::Msg(format!("job tell: {m}"));
    let (to, text) = (p.pos[0].clone(), p.pos[1..].join(" "));
    let from = who_am_i(None);
    if let Some(why) = refusal(&from, &text) {
        return Err(fail(why));
    }
    let wait = match crate::core::config::real_env("JOB_TELL_WAIT_S") {
        Some(v) => v.parse::<u64>().map_err(|e| fail(format!("JOB_TELL_WAIT_S={v}: {e}")))?,
        None => WAIT_S,
    };
    let mut b = [0u8; 6];
    random::fill(&mut b).map_err(|e| fail(format!("cannot read random bytes: {e}")))?;
    let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let d = dir(ctx.state.dir());
    create_dir_all(&d).map_err(|e| fail(e.to_string()))?;
    let path = d.join(format!("{id}.json"));
    let rec = json!({"id": id, "t": when::now(), "from": from, "to": to, "text": text, "state": "queued"});
    write_atomic(&path, rec.to_string().as_bytes(), Mode::Default).map_err(|e| fail(e.to_string()))?;
    if p.flag("no_wait") {
        println!("{id} {}", path.display());
        return Ok(0);
    }
    let t0 = Instant::now();
    loop {
        let text = std::fs::read_to_string(&path).map_err(|e| fail(format!("cannot read {}: {e}", path.display())))?;
        let r: Value = serde_json::from_str(&text).map_err(|e| fail(format!("{}: {e}", path.display())))?;
        match r["state"].as_str() {
            Some("sent") => {
                println!("sent to {}", r["title"].as_str().unwrap_or(&to)); // fallback: the name asked for, if the server wrote no title
                return Ok(0);
            }
            Some("failed") => return Err(fail(format!("not sent: {}", r["why"].as_str().unwrap_or("no reason was recorded")))), // fallback: a failure with no reason says so
            state if t0.elapsed() >= Duration::from_secs(wait) => {
                return Err(Fail::Msg(if state == Some("sending") {
                    format!("the delivery is still running after {wait} s; its outcome will be written to {}", path.display())
                } else {
                    format!("no dashboard answered in {wait} s; the request stays queued at {}", path.display())
                }));
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}
