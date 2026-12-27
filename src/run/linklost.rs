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
/// How long a start that got no answer is asked about before the job fails: ssh broke off before the machine's first line, so
/// the run may or may not have started. `link_lost_for` counts only once the run has been seen started or going.
pub const START_UNKNOWN_FOR: Duration = Duration::from_secs(180);
/// What a job's note says when it gave up on a start that got no answer (`job again` looks for it).
pub const START_NOT_KNOWN: &str = "whether the run started there is not known";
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

/// Whether the job's run is known to have ended on its machine while the job still waits for the link (for its files).
pub fn run_ended(rec: &JobRecord) -> bool {
    rec.state() == JobState::LinkLost.as_str() && rec.get(KEY).is_some_and(|l| l.get("run_exit").is_some_and(|c| !c.is_null()))
}

/// What a job's log says of its run when ssh ended with [`SSH_ERROR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Logged {
    /// A follower found no run there, or the command is from before the script said where it is: the 255 stands.
    Not,
    /// The machine's first line never came back: the run may have started all the same.
    Unknown,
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
    let (mut line, mut reached, mut never) = (Vec::new(), false, false);
    while lines.read_until(b'\n', &mut line).map_err(read)? > 0 {
        let text = String::from_utf8_lossy(&line);
        never |= never_connected(&text);
        match said(&text, run_id) {
            Some(Said::Reached) => reached = true,
            Some(Said::Exit(c)) => return Ok(Logged::Ended(c)),
            Some(Said::NotFound) => return Ok(Logged::Not),
            Some(Said::Lost) => return Ok(Logged::Lost),
            Some(Said::Running) | None => {}
        }
        line.clear();
    }
    Ok(match (reached, never) {
        (true, _) => Logged::MayGoOn,
        (false, true) => Logged::Not,
        (false, false) => Logged::Unknown,
    })
}

/// Whether a line is ssh saying it never got a connection to run anything on: no such name, no TCP connection, or no login.
fn never_connected(line: &str) -> bool {
    let line = line.trim_end();
    line.starts_with("ssh: Could not resolve hostname ")
        || line.starts_with("ssh: connect to host")
        || line.starts_with("Connection timed out during banner exchange")
        || line.contains(": Permission denied (")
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
    /// The run's exit code, once it is known and only its files are still to come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_exit: Option<i64>,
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
    /// It ended without saying how the run ended: no answer, or a drop.
    Open(String),
    Ended(i64),
    Vanished,
    NotFound,
    Stopped,
}

/// Which of the run's log bytes the job's log already holds, so that each is written once. The first call wrote the run's output
/// into the job's log itself, followed by ssh's own words: the first follower's bytes are compared with what is there, and from the
/// first difference on they are new. After that the count is exact and the follower asks for the rest only.
enum Seam {
    /// `[from, end)` of the job's log may be the run's first bytes.
    Unmatched { from: u64, end: u64 },
    /// This many bytes of the run's log are in the job's log.
    Held(u64),
}

impl Seam {
    /// The seam of a job's log as it stands: after the first `reached` line and the script's lines that follow it.
    fn of(log: &std::path::Path, run_id: &str) -> Result<Seam> {
        let read = |e| Error::io("read", log, e);
        let mut r = BufReader::new(std::fs::File::open(log).map_err(read)?);
        let (mut line, mut at, mut from) = (Vec::new(), 0u64, None);
        loop {
            let n = r.read_until(b'\n', &mut line).map_err(read)? as u64;
            if n == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            match (from, said(&text, run_id)) {
                (None, Some(Said::Reached)) => from = Some(at + n),
                (Some(f), s) if f == at && (s.is_some() || text.starts_with("### following the run already started")) => from = Some(at + n),
                _ => {}
            }
            at += n;
            line.clear();
        }
        // fallback: a log with no `reached` line holds nothing of the run
        Ok(Seam::Unmatched { from: from.unwrap_or(at), end: at })
    }

    /// The byte of the run's log to ask for.
    fn ask_from(&self) -> u64 {
        match self {
            Seam::Unmatched { .. } => 0,
            Seam::Held(n) => *n,
        }
    }
}

/// One attempt's writing of the run's bytes into the job's log.
struct Sink {
    path: std::path::PathBuf,
    file: std::fs::File,
    /// Bytes of the run's log this attempt has seen to be in the job's log, and the part of them after the last newline.
    same: u64,
    tail: Vec<u8>,
}

impl Sink {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        self.file.write_all(bytes).map_err(|e| Error::io("write", &self.path, e))
    }

    /// Take the run's next bytes: those already in the job's log are passed over, the rest written.
    fn run_bytes(&mut self, seam: &mut Seam, chunk: &[u8]) -> Result<()> {
        let (from, end) = match seam {
            Seam::Held(n) => {
                *n += chunk.len() as u64;
                return self.put(chunk);
            }
            Seam::Unmatched { from, end } => (*from, *end),
        };
        let at = from + self.same;
        let mut old = vec![0; chunk.len().min(usize::try_from(end.saturating_sub(at)).unwrap_or(usize::MAX))]; // fallback: more than the chunk is never read
        std::fs::File::open(&self.path).and_then(|f| std::os::unix::fs::FileExt::read_exact_at(&f, &mut old, at)).map_err(|e| Error::io("read", &self.path, e))?;
        let alike = old.iter().zip(chunk).take_while(|(a, b)| a == b).count();
        match chunk[..alike].iter().rposition(|b| *b == b'\n') {
            Some(i) => self.tail = chunk[i + 1..alike].to_vec(),
            None => self.tail.extend_from_slice(&chunk[..alike]),
        }
        self.same += alike as u64;
        if alike < chunk.len() {
            // new from here: a line cut by the drop is written again whole
            let held = self.same + (chunk.len() - alike) as u64;
            let again = std::mem::take(&mut self.tail);
            self.put(&again)?;
            self.put(&chunk[alike..])?;
            *seam = Seam::Held(held);
        }
        Ok(())
    }
}

/// Where the start of the run stands for the one following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// The machine said it reached the script.
    Seen,
    /// The link broke before the machine's first line came back.
    Unknown,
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

    fn drop_now(&mut self, then: &str) -> Result<()> {
        self.link.dropped_at = when::now();
        self.mark(Some(What::Dropped), Some(JobState::LinkLost))?;
        self.line(&format!("the ssh link to {} dropped; {then}", self.on))
    }

    /// Run the follow command once. Nothing is written to the log unless the machine answers: then its output is, as it comes.
    /// Returns what it came to, and whether it saw the run still going.
    fn attempt(&mut self, cmd: &str, cwd: &str, env: &HashMap<String, String>, seam: &mut Seam, stop: &Stop) -> Result<(Attempt, bool)> {
        self.link.attempts += 1;
        let n = self.link.attempts;
        self.mark(None, None)?;
        let mut c = Command::new("/bin/bash");
        c.arg("-c").arg(on::follow_from(cmd, seam.ask_from())).current_dir(cwd).env_clear().envs(env).env("JOB_ID", self.id).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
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
        // the run's log comes on stdout; what the script and ssh say comes on stderr
        let out = child.stdout.take().ok_or_else(|| Error::Other("the reattach command has no output pipe".into()))?;
        let errs = child.stderr.take().ok_or_else(|| Error::Other("the reattach command has no error pipe".into()))?;
        let (tx, rx) = mpsc::channel::<(Pipe, Vec<u8>)>();
        read_into(out, Pipe::Out, tx.clone());
        read_into(errs, Pipe::Err, tx);
        let log_path = self.ctx.state.log_path(self.id);
        let mut sink: Option<Sink> = None;
        // what came before the machine answered
        let (mut early_out, mut early_err) = (Vec::new(), Vec::new());
        let (mut line, mut end, mut running) = (Vec::new(), None, false);
        let mut exited: Option<(i64, Instant)> = None;
        // until the machine answers, the attempt has `link_reach`, however little is left of the window it started in
        let started = Instant::now();
        let limit = self.ctx.cfg.link_reach;
        // a script without marker lines answers by its output, and says how the run ended by its exit code
        let marks = on::says_where_it_is(cmd);
        let (mut heard, mut timed_out) = (Instant::now(), false);
        loop {
            let got = rx.recv_timeout(self.ctx.timing.child_poll);
            // fallback: no chunk this round (a quiet command, or the pipes closed); the exit is looked at below
            if let Ok((pipe, chunk)) = &got {
                heard = Instant::now();
                let mut answered = false;
                let mut news = Vec::new();
                if *pipe == Pipe::Err {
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
                }
                match (&mut sink, pipe) {
                    (Some(s), Pipe::Out) => s.run_bytes(seam, chunk)?,
                    (Some(s), Pipe::Err) => s.put(chunk)?,
                    (None, Pipe::Out) => early_out.extend_from_slice(chunk),
                    (None, Pipe::Err) => early_err.extend_from_slice(chunk),
                }
                if !marks && sink.is_none() && (*pipe == Pipe::Out || news.contains(&Said::NotFound)) {
                    answered = true;
                }
                if answered && sink.is_none() {
                    self.line(&format!("reattach attempt {n} to {} reached it; the run's log follows from where it stopped", self.on))?;
                    let mut s = Sink { path: log_path.clone(), file: open_append(&log_path)?, same: 0, tail: Vec::new() };
                    s.put(&early_err)?;
                    s.run_bytes(seam, &early_out)?;
                    sink = Some(s);
                }
                if !marks && *pipe == Pipe::Out && !running {
                    running = true;
                    self.mark(Some(What::Reattached), Some(JobState::Running))?;
                }
                for s in news {
                    match s {
                        Said::Running if sink.is_some() => {
                            running = true;
                            self.mark(Some(What::Reattached), Some(JobState::Running))?;
                        }
                        Said::Exit(c) if sink.is_some() => end = Some(Attempt::Ended(c)),
                        Said::NotFound if sink.is_some() => end = Some(Attempt::NotFound),
                        Said::Lost if sink.is_some() => end = Some(Attempt::Vanished),
                        _ => {}
                    }
                }
            }
            if exited.is_none() {
                if let Some(s) = child.try_wait().map_err(|e| Error::Other(format!("cannot wait for the reattach command: {e}")))? {
                    exited = Some((rc_of(s), Instant::now()));
                }
                self.ctx.be.reap_orphans(child.id())?;
            }
            // every phase has a deadline but one: a run seen going may be silent for hours, and there ssh's own probes end a dead link
            let due = match &sink {
                None => started.elapsed() >= limit,
                Some(_) => (!running || end.is_some()) && heard.elapsed() >= self.ctx.cfg.link_reach,
            };
            if due && exited.is_none() && !timed_out {
                timed_out = true;
                stop.kill_child();
            }
            // all output read, or something else keeps a pipe open after the command ended and nothing has come for a while
            if let Some((rc, at)) = exited {
                let quiet = Duration::from_secs(5);
                if matches!(got, Err(mpsc::RecvTimeoutError::Disconnected)) || (at.elapsed() > quiet && heard.elapsed() > quiet) {
                    let came = if stop.is_set() {
                        Attempt::Stopped
                    } else if let Some(end) = end {
                        end
                    } else if !marks && sink.is_some() && rc != SSH_ERROR && !timed_out {
                        Attempt::Ended(rc)
                    } else {
                        let text = String::from_utf8_lossy(&early_err);
                        // fallback: a command that printed nothing is named by its exit code alone
                        let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no output");
                        Attempt::Open(if timed_out {
                            format!("no answer (nothing within {:.0} s)", if sink.is_some() { self.ctx.cfg.link_reach } else { limit }.as_secs_f64())
                        } else if sink.is_none() {
                            format!("no answer (exit {rc}: {})", last.trim())
                        } else if rc == SSH_ERROR {
                            "reached it, and the link dropped again".into()
                        } else {
                            format!("reached it, and ended (exit {rc}) without saying how the run stands")
                        })
                    };
                    return Ok((came, running));
                }
            }
            if stop.since().is_some_and(|t| t > self.ctx.timing.kill_after) {
                stop.kill_child();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pipe {
    Out,
    Err,
}

/// Send what `from` gives to `tx` until it closes.
fn read_into(mut from: impl Read + Send + 'static, pipe: Pipe, tx: mpsc::Sender<(Pipe, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // fallback: a read error of the pipe ends the reading as its end does; the command's exit code still decides
        while let Ok(n @ 1..) = from.read(&mut buf) {
            // fallback: the receiver is gone only when the attempt is over, so there is nothing left to read for
            if tx.send((pipe, buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
}

/// Follow the run of job `run_id` again for job `id`, whose ssh ended with [`SSH_ERROR`] while the run may go on.
pub fn follow(ctx: &Ctx, id: &str, run_id: &str, rec: &JobRecord, start: Start, env: &HashMap<String, String>, stop: &Stop) -> Result<Followed> {
    let text = |k: &str| rec.str(k).ok_or_else(|| Error::Record(format!("{id}: record has no `{k}`")));
    let (on_name, cwd) = (text("on")?, text("cwd")?);
    let cmd = on::follow_command(text("cmd")?, run_id)?;
    let lost_for = &ctx.cfg.link_lost_for;
    let mut seam = Seam::of(&ctx.state.log_path(id), run_id)?;
    let mut start = start;
    // what ssh said as it broke off, for a job that ends without ever hearing from the machine
    let said_by_ssh = last_words(&ctx.state.log_path(id))?;
    // an unanswered start has this many attempts with the link not down: the time the VPN is down does not count
    let short = ctx.cfg.link_start.min(lost_for.limit);
    let most = (short.as_secs_f64() / ctx.cfg.link_retry.as_secs_f64()).ceil().max(1.0) as u32;
    let mut tried = 0;
    let mut f = Follow { ctx, id, run_id, on: on_name, link: LinkRecord::default() };
    f.drop_now(match start {
        Start::Seen => "the run there goes on and will be followed again",
        Start::Unknown => "before the machine answered: it will be asked whether the run started",
    })?;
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
        tried += u32::from(link_at(ctx.state.dir(), when::now()) != Link::Down);
        let fault = |why: String| Followed { rc: crate::core::record::JOB_FAULT_EXIT, fault: Some(why) };
        let (came, running) = f.attempt(&cmd, cwd, env, &mut seam, stop)?;
        if running {
            start = Start::Seen;
        }
        match came {
            Attempt::Open(why) => {
                f.line(&format!("reattach attempt {} to {on_name}: {why}", f.link.attempts))?;
                // the clock starts again only from a time the run was seen going
                if running {
                    f.drop_now("the run there goes on and will be followed again")?;
                } else if over || when::now() - f.link.dropped_at >= lost_for.limit.as_secs_f64() || (start == Start::Unknown && tried >= most) {
                    f.mark(Some(What::GaveUp), None)?;
                    let why = match start {
                        Start::Seen => format!("link lost for {}; the run may still be going on {on_name}: job reattach {id}", lost_for.text),
                        Start::Unknown => format!("{said_by_ssh}; no answer from {on_name} in {tried} attempts, so {START_NOT_KNOWN}: job reattach {id}"),
                    };
                    return Ok(Followed { rc: SSH_ERROR, fault: Some(why) });
                }
            }
            Attempt::Ended(exit) => {
                f.mark(Some(What::Ended { exit }), Some(JobState::Running))?;
                return Ok(Followed { rc: exit, fault: None });
            }
            Attempt::Vanished => {
                f.mark(Some(What::Vanished), None)?;
                return Ok(fault("outcome lost on the node: the run left no readable exit code (it was killed, the machine restarted, or its disk filled)".into()));
            }
            Attempt::NotFound => {
                f.mark(Some(What::NotFound), None)?;
                // a run that was never seen never started: the 255 stands as it did
                return Ok(match start {
                    Start::Seen => fault("remote run not found after the link dropped".into()),
                    Start::Unknown => Followed { rc: SSH_ERROR, fault: None },
                });
            }
            Attempt::Stopped => return Ok(Followed { rc: SSH_ERROR, fault: None }),
        }
    }
}

/// The last line of a job's log that is neither a heading of the job's own nor empty.
fn last_words(log: &std::path::Path) -> Result<String> {
    let read = |e| Error::io("read", log, e);
    let mut last = None;
    for line in BufReader::new(std::fs::File::open(log).map_err(read)?).split(b'\n') {
        let line = String::from_utf8_lossy(&line.map_err(read)?).trim().to_string();
        if !line.is_empty() && !line.starts_with("###") {
            last = Some(line);
        }
    }
    // fallback: an ssh that broke off without a word is said to have
    Ok(last.unwrap_or_else(|| "ssh ended with 255 and said nothing".into()))
}

/// `--fetch` after a run that ended with `exit`. A link that fails leaves the job `link-lost`, its exit code kept, and the fetch is
/// tried again for `link_lost_for`; then the job ends as the run did, saying that its files were not fetched and how to fetch them.
pub fn fetch(ctx: &Ctx, id: &str, rec: &JobRecord, exit: i64, state: &str, note: Option<String>, stop: &Stop) -> Result<on::Ended> {
    let log_path = ctx.state.log_path(id);
    let lost_for = &ctx.cfg.link_lost_for;
    let mut lost: Option<Follow> = None;
    loop {
        let why = {
            let mut log = open_append(&log_path)?;
            match on::fetch_if_done(&["ssh"], &["rsync"], (&ctx.cfg.machines_file, &ctx.cfg.never_on, ctx.cfg.ssh_alive), rec, state, note.clone(), &mut log) {
                Ok(ended) => {
                    if let Some(mut f) = lost {
                        f.mark(None, Some(JobState::Running))?;
                    }
                    return Ok(ended);
                }
                Err(on::LinkDown(why)) => why,
            }
        };
        let mut f = match lost.take() {
            Some(l) => l,
            None => {
                // fallback: a job whose link never dropped before has no link record yet
                let link = LinkRecord::of(&ctx.state.read_job(id)?)?.unwrap_or_default();
                let on_name = rec.str("on").ok_or_else(|| Error::Record(format!("{id}: record has no `on`")))?;
                let mut f = Follow { ctx, id, run_id: id, on: on_name, link };
                f.link.run_exit = Some(exit);
                f.drop_now(&format!("the run ended with exit {exit}; its files will be fetched once the link is back"))?;
                f
            }
        };
        f.link.attempts += 1;
        f.mark(None, None)?;
        f.line(&why)?;
        let kept = |why: String| on::Ended { state: state.into(), note: Some(format!("the run ended with exit {exit}; its files were NOT fetched ({why}): fetch them with job reattach {id}")), fetched: None };
        if when::now() - f.link.dropped_at >= lost_for.limit.as_secs_f64() {
            f.mark(Some(What::GaveUp), Some(JobState::Running))?;
            return Ok(kept(format!("link lost for {}", lost_for.text)));
        }
        let next = Instant::now() + ctx.cfg.link_retry;
        while Instant::now() < next || (link_at(ctx.state.dir(), when::now()) == Link::Down && when::now() - f.link.dropped_at < lost_for.limit.as_secs_f64()) {
            if stop.is_set() {
                return Ok(on::Ended { state: "stopped".into(), ..kept("the job was stopped while it waited for the link".into()) });
            }
            std::thread::sleep(ctx.timing.child_poll);
        }
        lost = Some(f);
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
