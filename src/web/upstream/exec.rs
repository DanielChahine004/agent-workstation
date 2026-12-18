//! Outside commands with a deadline: `gh`, the bug ledger. Output is collected on reader threads so a full pipe cannot stall the
//! child; a child past its deadline is killed.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Done {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub enum Failed {
    /// The program could not be started: its `strerror` text.
    Spawn(String),
    TimedOut,
    /// Waiting for the child or reading its output broke.
    Io(String),
}

fn pump(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut b = Vec::new();
        r.read_to_end(&mut b)?;
        Ok(b)
    })
}

pub fn capture(cmd: &mut Command, secs: f64) -> Result<Done, Failed> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| Failed::Spawn(super::jv::strerror(&e)))?;
    let out = pump(child.stdout.take().expect("stdout is piped"));
    let err = pump(child.stderr.take().expect("stderr is piped"));
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => return Err(Failed::Io(e.to_string())),
        }
        if Instant::now() >= end {
            child.kill().map_err(|e| Failed::Io(e.to_string()))?;
            child.wait().map_err(|e| Failed::Io(e.to_string()))?;
            return Err(Failed::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    let join = |h: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| match h.join() {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => Err(Failed::Io(e.to_string())),
        Err(e) => Err(Failed::Io(format!("a reader thread panicked: {e:?}"))),
    };
    Ok(Done { code: status.code(), stdout: join(out)?, stderr: join(err)? })
}
