//! Subprocess helper: run a command, capture its output, give up after a time limit.

use super::handover::HeldStopSignals;
use crate::core::{Error, Result};
use std::io::{ErrorKind, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Out {
    /// The process id of the command that ran (it has ended).
    pub pid: u32,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }
}

/// Run `cmd`, wait at most `limit` (None = no limit). A command that cannot start, or that is still running at the limit
/// (it is killed), is an error naming the command.
pub fn run(cmd: &mut Command, limit: Option<Duration>) -> Result<Out> {
    start(cmd, None, limit, false, None)
}

/// As [`run_group`], and also killed whole as soon as `give_up` says so.
pub fn run_group_unless(cmd: &mut Command, limit: Duration, give_up: &dyn Fn() -> bool) -> Result<Out> {
    use std::os::unix::process::CommandExt;
    start(cmd.process_group(0), None, Some(limit), true, Some(give_up))
}

/// As [`run`], in a process group of its own that is killed whole at the limit: nothing the command started is left behind.
pub fn run_group(cmd: &mut Command, limit: Duration) -> Result<Out> {
    use std::os::unix::process::CommandExt;
    start(cmd.process_group(0), None, Some(limit), true, None)
}

/// `run`, with `input` on the command's stdin.
pub fn run_with_input(cmd: &mut Command, input: Vec<u8>, limit: Option<Duration>) -> Result<Out> {
    start(cmd, Some(input), limit, false, None)
}

fn start(cmd: &mut Command, input: Option<Vec<u8>>, limit: Option<Duration>, group: bool, give_up: Option<&dyn Fn() -> bool>) -> Result<Out> {
    let what = format!("{:?}", cmd.get_program());
    let mut child = cmd
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Other(format!("cannot run {what}: {e}")))?;
    let mut so = child.stdout.take().expect("piped");
    let mut se = child.stderr.take().expect("piped");
    // The threads below may outlive this call (a grandchild holds the pipes), so they start with the stop signals blocked: a
    // runner moving to an updated binary blocks them on its own thread, and one of these must not take them then (run/handover.rs).
    // The child is spawned already, with the caller's mask.
    let held = HeldStopSignals::hold()?;
    let t_in = input.map(|bytes| {
        let mut si = child.stdin.take().expect("piped");
        std::thread::spawn(move || si.write_all(&bytes))
    });
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        so.read_to_end(&mut b).map(|_| b)
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        se.read_to_end(&mut b).map(|_| b)
    });
    drop(held);
    let start = Instant::now();
    let mut ended = None;
    let status = loop {
        if ended.is_none() {
            ended = child.try_wait().map_err(|e| Error::Other(format!("cannot wait for {what}: {e}")))?;
        }
        // the pipes too: a grandchild that holds them open would otherwise keep the caller past the limit
        if let Some(s) = ended.filter(|_| t_out.is_finished() && t_err.is_finished()) {
            break s;
        }
        let given_up = give_up.is_some_and(|g| g());
        if given_up || limit.is_some_and(|l| start.elapsed() > l) {
            if group {
                // fallback: the group may be gone already; the timeout error that follows is the result
                let _ = rustix::process::kill_process_group(rustix::process::Pid::from_child(&child), rustix::process::Signal::KILL);
            }
            // fallback: the child may have exited already; the timeout error that follows is the result
            let _ = child.kill();
            // fallback: the child is being killed for a timeout; the timeout error that follows is the result
            let _ = child.wait();
            // the readers are left to end when the last holder of the pipes does
            let how = if given_up { "was given up" } else { "timed out" };
            return Err(Error::Other(format!("{what} {how} after {} s", start.elapsed().as_secs())));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(t) = t_in {
        match t.join().map_err(|_| Error::Other(format!("the writer of {what}'s stdin panicked")))? {
            // a command that ends without reading all of it breaks the pipe; its output and exit code are what it answered
            Err(e) if e.kind() != ErrorKind::BrokenPipe => return Err(Error::Other(format!("cannot write {what}'s stdin: {e}"))),
            _ => {}
        }
    }
    let so = t_out.join().map_err(|_| Error::Other(format!("the reader of {what}'s stdout panicked")))?.map_err(|e| Error::Other(format!("cannot read {what}'s stdout: {e}")))?;
    let se = t_err.join().map_err(|_| Error::Other(format!("the reader of {what}'s stderr panicked")))?.map_err(|e| Error::Other(format!("cannot read {what}'s stderr: {e}")))?;
    Ok(Out {
        pid: child.id(),
        code: status.code(),
        stdout: String::from_utf8_lossy(&so).into_owned(),
        stderr: String::from_utf8_lossy(&se).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_output_and_code() {
        let o = run(Command::new("sh").args(["-c", "echo a; echo b >&2; exit 3"]), None).unwrap();
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(3), "a\n", "b\n"));
    }

    #[test]
    fn timeout_is_an_error() {
        let e = run(Command::new("sleep").arg("5"), Some(Duration::from_millis(100))).unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
    }

    /// A grandchild that holds the pipes (git's slow hook) must not stretch the limit, whether the child ends or is killed.
    #[test]
    fn the_limit_holds_when_a_grandchild_keeps_the_pipes() {
        for script in ["sleep 30; true", "sleep 30 & exit 0"] {
            let t = Instant::now();
            let e = run(Command::new("sh").args(["-c", script]), Some(Duration::from_millis(200))).unwrap_err();
            assert!(e.to_string().contains("timed out") && t.elapsed() < Duration::from_secs(10), "{script}: {e} after {:?}", t.elapsed());
        }
    }

    #[test]
    fn missing_program_is_an_error() {
        let e = run(&mut Command::new("no-such-program-xyz"), None).unwrap_err();
        assert!(e.to_string().contains("no-such-program-xyz"), "{e}");
    }
}
