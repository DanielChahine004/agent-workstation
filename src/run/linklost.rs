//! An `--on` run whose ssh link dropped. ssh exits 255 for its own errors; the run on the machine is detached and goes on. The
//! job then reads `link-lost`, and its own runner follows the run again ([`on::follow_command`], the command `job reattach` runs,
//! forbidden to start anything) until the machine says how the run ended, says there is none, or `link_lost_for` has passed.
//!
//! The machine's script says where it is in lines `### job-link ID WHAT` (below); only those lines are believed.

use super::exec::{rc_of, Ctx, Stop};
use super::on;
use crate::core::record::{JobRecord, JobState};
use crate::core::state::{append, open_append};
use crate::core::{when, Error, Result};
use crate::web::vpn::{link_at, Link};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The record key that holds a [`LinkRecord`].
pub const KEY: &str = "link";
/// ssh's exit code for its own errors.
pub const SSH_ERROR: i64 = 255;
/// Events kept in a record.
const KEEP_EVENTS: usize = 50;

/// What the machine's script says of run `ID`, as `### job-link ID WHAT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    /// The script is about to start the run, or to follow it.
    Reached,
    /// A follower found the run still going.
    Running,
    /// A follower found no run.
    NotFound,
    /// The run ended with this exit code.
    Exit(i64),
    /// The run is gone without an exit code.
    Lost,
}

/// The line's text after `### job-link ID `, parsed; None for any other line.
pub fn said(line: &str, run_id: &str) -> Option<Said> {
    let mark = format!("### job-link {run_id} ");
    // the run's own last line may lack its newline, so the mark need not start the line
    let what = line[line.find(&mark)? + mark.len()..].trim_end();
    match what {
        "reached" => Some(Said::Reached),
        "running" => Some(Said::Running),
        "not-found" => Some(Said::NotFound),
        "lost" => Some(Said::Lost),
        _ => what.strip_prefix("exit ")?.parse().ok().map(Said::Exit), // fallback: any other text is not one of the script's lines
    }
}

/// What a job's log says of its run when ssh ended with [`SSH_ERROR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Logged {
    /// The run never reached the machine, or a follower found none there: the 255 stands.
    Not,
    /// It reached the machine and has not said how it ended: it may go on.
    MayGoOn,
    /// The machine said the run ended with this code, before the link broke.
    Ended(i64),
    /// The machine said the run is gone without an exit code.
    Lost,
}

pub fn logged(log: &std::path::Path, run_id: &str) -> Result<Logged> {
    let read = |e| Error::io("read", log, e);
    let mut lines = BufReader::new(std::fs::File::open(log).map_err(read)?);
    let (mut line, mut reached) = (Vec::new(), false);
    while lines.read_until(b'\n', &mut line).map_err(read)? > 0 {
        match said(&String::from_utf8_lossy(&line), run_id) {
            Some(Said::Reached) => reached = true,
            Some(Said::Exit(c)) => return Ok(Logged::Ended(c)),
            Some(Said::NotFound) => return Ok(Logged::Not),
            Some(Said::Lost) => return Ok(Logged::Lost),
            Some(Said::Running) | None => {}
        }
        line.clear();
    }
    Ok(if reached { Logged::MayGoOn } else { Logged::Not })
}

/// One thing that happened to the link, with its time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub at: f64,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "kebab-case")]
pub enum What {
    Dropped,
    /// Followed again; the run is still going.
    Reattached,
    Ended { exit: i64 },
    /// The run is gone without an exit code.
    Vanished,
    NotFound,
    GaveUp,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkRecord {
    /// When the link last dropped.
    pub dropped_at: f64,
    /// Attempts to reattach, all drops together.
    pub attempts: u32,
    pub events: Vec<Event>,
}

impl LinkRecord {
    pub fn of(rec: &JobRecord) -> Result<Option<LinkRecord>> {
        rec.get(KEY).map(|v| serde_json::from_value(v.clone()).map_err(|e| Error::Record(format!("{}: `{KEY}`: {e}", rec.id())))).transpose()
    }
}

/// How the run ended, for the job's end: its exit code, and why the job fails when the machine gave none.
pub struct Followed {
    pub rc: i64,
    pub fault: Option<String>,
}

/// What one attempt came to.
enum Attempt {
    /// The machine did not answer.
    NoAnswer(String),
    /// The machine answered and the link dropped again.
    Dropped,
    Ended(i64),
    Vanished,
    NotFound,
    Stopped,
}

struct Follow<'a, 'c> {
    ctx: &'a Ctx<'c>,
    id: &'a str,
    run_id: &'a str,
    on: &'a str,
    link: LinkRecord,
}

impl Follow<'_, '_> {
    fn line(&self, text: &str) -> Result<()> {
        append(&self.ctx.state.log_path(self.id), format!("\n### link lost: {text}\n").as_bytes())
    }

    /// Write the link's record, with `what` as a new event, and the job's state (a paused job keeps `paused`).
    fn mark(&mut self, what: Option<What>, state: Option<JobState>) -> Result<()> {
        if let Some(what) = what {
            self.link.events.push(Event { at: when::now(), what });
            let over = self.link.events.len().saturating_sub(KEEP_EVENTS);
            self.link.events.drain(..over);
        }
        let value = serde_json::to_value(&self.link).map_err(|e| Error::Other(format!("cannot store the link record: {e}")))?;
        self.ctx.state.update_job(self.id, |r| {
            r.set(KEY, value.clone());
            if let Some(s) = state {
                let key = if r.state() == JobState::Paused.as_str() { "paused_from" } else { "state" };
                r.set(key, s.as_str());
            }
        })?;
        Ok(())
    }

    fn drop_now(&mut self) -> Result<()> {
        self.link.dropped_at = when::now();
        self.mark(Some(What::Dropped), Some(JobState::LinkLost))?;
        self.line(&format!("the ssh link to {} dropped; the run there goes on and will be followed again", self.on))
    }

    /// Run the follow command once. Nothing is written to the log unless the machine answers: then its output is, as it comes.
    fn attempt(&mut self, cmd: &str, cwd: &str, env: &HashMap<String, String>, stop: &Stop) -> Result<Attempt> {
        self.link.attempts += 1;
        let n = self.link.attempts;
        self.mark(None, None)?;
        let mut c = Command::new("/bin/bash");
        c.arg("-c").arg(format!("exec 2>&1\n{cmd}")).current_dir(cwd).env_clear().envs(env).env("JOB_ID", self.id).stdin(Stdio::null()).stdout(Stdio::piped());
        // SAFETY: between fork and exec only `setsid`, an async-signal-safe syscall that allocates nothing
        unsafe {
            c.pre_exec(|| rustix::process::setsid().map(|_| ()).map_err(std::io::Error::from));
        }
        let mut child = c.spawn().map_err(|e| Error::Other(format!("cannot start the reattach command (bash -c in {cwd}): {e}")))?;
        stop.watch_child(child.id());
        self.ctx.be.note_command(self.id, child.id())?;
        if stop.is_set() {
            stop.request();
        }
        let mut out = child.stdout.take().ok_or_else(|| Error::Other("the reattach command has no output pipe".into()))?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            // fallback: a read error of the pipe ends the reading as its end does; the command's exit code still decides
            while let Ok(n @ 1..) = out.read(&mut buf) {
                // fallback: the receiver is gone only when the attempt is over, so there is nothing left to read for
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let log_path = self.ctx.state.log_path(self.id);
        let mut log = None;
        let (mut held, mut line, mut end) = (Vec::new(), Vec::new(), None);
        let mut exited: Option<(i64, Instant)> = None;
        // until the machine answers, the attempt has `link_reach`, and no longer than is left of `link_lost_for`
        let started = Instant::now();
        let left = self.ctx.cfg.link_lost_for.limit.as_secs_f64() - (when::now() - self.link.dropped_at);
        let limit = if left > 0.0 { self.ctx.cfg.link_reach.min(Duration::from_secs_f64(left)) } else { self.ctx.cfg.link_reach };
        let mut timed_out = false;
        loop {
            let got = rx.recv_timeout(self.ctx.timing.child_poll);
            // fallback: no chunk this round (a quiet command, or the pipe closed); the exit is looked at below
            if let Ok(chunk) = &got {
                let mut answered = false;
                let mut news = Vec::new();
                for b in chunk {
                    line.push(*b);
                    if *b == b'\n' {
                        match said(&String::from_utf8_lossy(&line), self.run_id) {
                            Some(Said::Reached) => answered = true,
                            Some(s) => news.push(s),
                            None => {}
                        }
                        line.clear();
                    }
                }
                held.extend_from_slice(chunk);
                if answered {
                    self.line(&format!("reattach attempt {n} to {} reached it; the run's log follows from its start", self.on))?;
                    log = Some(open_append(&log_path)?);
                }
                if let Some(f) = log.as_mut() {
                    use std::io::Write;
                    f.write_all(&held).map_err(|e| Error::io("write", &log_path, e))?;
                    held.clear();
                    for s in news {
                        match s {
                            Said::Running => self.mark(Some(What::Reattached), Some(JobState::Running))?,
                            Said::Exit(c) => end = Some(Attempt::Ended(c)),
                            Said::NotFound => end = Some(Attempt::NotFound),
                            Said::Lost => end = Some(Attempt::Vanished),
                            Said::Reached => {}
                        }
                    }
                }
            }
            if exited.is_none() {
                if let Some(s) = child.try_wait().map_err(|e| Error::Other(format!("cannot wait for the reattach command: {e}")))? {
                    exited = Some((rc_of(s), Instant::now()));
                }
                self.ctx.be.reap_orphans(child.id())?;
            }
            if log.is_none() && exited.is_none() && !timed_out && started.elapsed() >= limit {
                timed_out = true;
                stop.kill_child();
            }
            // all output read, or something else keeps the pipe open after the command ended
            if let Some((rc, at)) = exited {
                if matches!(got, Err(mpsc::RecvTimeoutError::Disconnected)) || at.elapsed() > Duration::from_secs(5) {
                    return Ok(if stop.is_set() {
                        Attempt::Stopped
                    } else if let Some(end) = end {
                        end
                    } else if log.is_some() {
                        Attempt::Dropped
                    } else {
                        let text = String::from_utf8_lossy(&held);
                        // fallback: a command that printed nothing is named by its exit code alone
                        let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no output");
                        Attempt::NoAnswer(if timed_out { format!("nothing within {:.0} s", limit.as_secs_f64()) } else { format!("exit {rc}: {}", last.trim()) })
                    });
                }
            }
            if stop.since().is_some_and(|t| t > self.ctx.timing.kill_after) {
                stop.kill_child();
            }
        }
    }
}

/// Follow the run of job `run_id` again for job `id`, whose ssh ended with [`SSH_ERROR`] while the run may go on.
pub fn follow(ctx: &Ctx, id: &str, run_id: &str, rec: &JobRecord, env: &HashMap<String, String>, stop: &Stop) -> Result<Followed> {
    let text = |k: &str| rec.str(k).ok_or_else(|| Error::Record(format!("{id}: record has no `{k}`")));
    let (on_name, cwd) = (text("on")?, text("cwd")?);
    let cmd = on::follow_command(text("cmd")?, run_id)?;
    let lost_for = &ctx.cfg.link_lost_for;
    let mut f = Follow { ctx, id, run_id, on: on_name, link: LinkRecord::default() };
    f.drop_now()?;
    let mut next = Instant::now() + ctx.cfg.link_retry;
    let mut vpn_down = false;
    loop {
        if stop.is_set() {
            return Ok(Followed { rc: SSH_ERROR, fault: None });
        }
        let over = when::now() - f.link.dropped_at > lost_for.limit.as_secs_f64();
        // the machine is asked once more before giving up, whatever the VPN reading says
        if Instant::now() < next && !over {
            std::thread::sleep(ctx.timing.child_poll);
            continue;
        }
        next = Instant::now() + ctx.cfg.link_retry;
        if !over && link_at(ctx.state.dir(), when::now()) == Link::Down {
            if !vpn_down {
                f.line("the VPN is down: not trying until it is up")?;
                vpn_down = true;
            }
            continue;
        }
        vpn_down = false;
        let fault = |why: String| Followed { rc: crate::core::record::JOB_FAULT_EXIT, fault: Some(why) };
        match f.attempt(&cmd, cwd, env, stop)? {
            Attempt::NoAnswer(why) => {
                f.line(&format!("reattach attempt {} to {on_name}: no answer ({why})", f.link.attempts))?;
                if over || when::now() - f.link.dropped_at >= lost_for.limit.as_secs_f64() {
                    f.mark(Some(What::GaveUp), None)?;
                    let why = format!("link lost for {}; the run may still be going on {on_name}: job reattach {id}", lost_for.text);
                    return Ok(Followed { rc: SSH_ERROR, fault: Some(why) });
                }
            }
            Attempt::Dropped => f.drop_now()?,
            Attempt::Ended(exit) => {
                f.mark(Some(What::Ended { exit }), Some(JobState::Running))?;
                return Ok(Followed { rc: exit, fault: None });
            }
            Attempt::Vanished => {
                f.mark(Some(What::Vanished), None)?;
                return Ok(fault("the run ended without writing its exit code while the link was down: it was killed, or the machine restarted".into()));
            }
            Attempt::NotFound => {
                f.mark(Some(What::NotFound), None)?;
                return Ok(fault("remote run not found after the link dropped".into()));
            }
            Attempt::Stopped => return Ok(Followed { rc: SSH_ERROR, fault: None }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_scripts_own_lines_for_this_run_are_believed() {
        let id = "1221-173917-5e74";
        assert_eq!(said("### job-link 1221-173917-5e74 reached\n", id), Some(Said::Reached));
        assert_eq!(said("no newline at its end### job-link 1221-173917-5e74 exit 3\n", id), Some(Said::Exit(3)));
        // the job's header prints the script, where the ID is still `$J`
        assert_eq!(said("echo \"### job-link $J reached\"", id), None);
        assert_eq!(said("### job-link 1221-000000-aaaa exit 0", id), None);
    }
}
