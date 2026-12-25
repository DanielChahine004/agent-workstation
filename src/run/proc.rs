//! Subprocess helper: run a command, capture its output, give up after a time limit.

use crate::core::{Error, Result};
use std::io::Read;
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
    let what = format!("{:?}", cmd.get_program());
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Other(format!("cannot run {what}: {e}")))?;
    let mut so = child.stdout.take().expect("piped");
    let mut se = child.stderr.take().expect("piped");
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        so.read_to_end(&mut b).map(|_| b)
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        se.read_to_end(&mut b).map(|_| b)
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| Error::Other(format!("cannot wait for {what}: {e}")))? {
            Some(s) => break s,
            None => {
                if limit.is_some_and(|l| start.elapsed() > l) {
                    // fallback: the child may have exited already; the timeout error that follows is the result
                    let _ = child.kill();
                    // fallback: the child is being killed for a timeout; the timeout error that follows is the result
                    let _ = child.wait();
                    // fallback: the child is being killed for a timeout; the timeout error that follows is the result
                    let _ = t_out.join();
                    // fallback: the child is being killed for a timeout; the timeout error that follows is the result
                    let _ = t_err.join();
                    return Err(Error::Other(format!("{what} timed out after {} s", start.elapsed().as_secs())));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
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
