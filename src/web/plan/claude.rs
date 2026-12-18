//! Running Claude Code's own command line for the gauges: `claude -p /usage` (plan limits), `claude --version`, `claude auth status`
//! and `claude auth login`. A trait, so tests inject a runner and never start the real `claude`.

use crate::core::state::create_dir_all;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `claude -p /usage` is asked for at most this long (job.py `PLAN_TIMEOUT_S`).
pub const USAGE_TIMEOUT_S: u64 = 180;
/// `--version` and `auth status` (job.py: 30 s).
pub const QUICK_TIMEOUT_S: u64 = 30;
/// The arguments of the usage call (job.py `USAGE_CMD`): the local `/usage` command, no model reply, no session file.
pub const USAGE_ARGS: [&str; 10] = ["-p", "/usage", "--model", "haiku", "--tools", "", "--safe-mode", "--output-format", "json", "--no-session-persistence"];

/// A sign-in in progress: the process, where to write the code, and what it prints (stdout and stderr together).
pub struct Login {
    pub child: Arc<Mutex<Child>>,
    pub stdin: Arc<Mutex<Option<ChildStdin>>>,
    pub out: Box<dyn Read + Send>,
}

/// The `claude` command line. Every error text names the cause.
pub trait Claude: Send + Sync {
    /// stdout of the `/usage` call. A call with no answer in time is killed and reported as `no answer in N s`.
    fn usage(&self) -> Result<String, String>;
    /// `claude --version`, trimmed; an empty answer is an error.
    fn version(&self) -> Result<String, String>;
    /// stdout of `claude auth status`.
    fn auth_status(&self) -> Result<String, String>;
    /// Start `claude auth login --claudeai` with stdin and stdout piped, stderr into stdout.
    fn login(&self) -> Result<Login, String>;
}

/// The real thing: `exe` (a path, or a name the PATH finds) run in `cwd`, a folder of its own so its session file stays out of any project.
pub struct ClaudeCli {
    pub exe: String,
    pub cwd: PathBuf,
}

impl ClaudeCli {
    fn command(&self, args: &[&str]) -> Result<Command, String> {
        if !self.cwd.exists() {
            create_dir_all(&self.cwd).map_err(|e| e.to_string())?;
        }
        let mut c = Command::new(&self.exe);
        c.args(args).current_dir(&self.cwd).stdin(Stdio::null());
        Ok(c)
    }

    /// stdout of a command, ended after `secs` (its process group killed).
    fn capture(&self, args: &[&str], secs: u64) -> Result<String, String> {
        use std::os::unix::process::CommandExt;
        let mut cmd = self.command(args)?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", self.exe))?;
        let mut out = child.stdout.take().expect("stdout was piped");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![];
            let r = out.read_to_end(&mut buf).map(|_| buf);
            // the receiver is gone when the call timed out; nobody wants the output then
            // fallback: the receiver is gone when the call timed out, which is logged on the next line
            if tx.send(r).is_err() {
                eprintln!("job serve: the output of a timed-out claude call was dropped");
            }
        });
        let end = Instant::now() + Duration::from_secs(secs);
        // the answer is complete when the output ends (as Python's `communicate`), so a process that left a helper holding the pipe is
        // waited for as well, until the time is up
        let got = rx.recv_timeout(end.saturating_duration_since(Instant::now()));
        match got {
            Ok(r) => {
                child.wait().map_err(|e| format!("waiting for {}: {e}", self.exe))?;
                let bytes = r.map_err(|e| format!("reading stdout of {}: {e}", self.exe))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
            // fallback: no answer in time is the reported cause: the call is killed and said to have timed out
            Err(_timeout_or_gone) => {
                kill_group(&child);
                child.wait().map_err(|e| format!("waiting for {}: {e}", self.exe))?;
                Err(format!("no answer in {secs} s"))
            }
        }
    }
}

fn kill_group(child: &Child) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        if let Err(e) = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL) {
            eprintln!("job serve: cannot kill the process group of pid {}: {e}", child.id());
        }
    }
}

impl Claude for ClaudeCli {
    fn usage(&self) -> Result<String, String> {
        self.capture(&USAGE_ARGS, USAGE_TIMEOUT_S)
    }

    fn version(&self) -> Result<String, String> {
        let t = self.capture(&["--version"], QUICK_TIMEOUT_S)?;
        let t = t.trim();
        if t.is_empty() {
            return Err(format!("{} --version printed nothing", self.exe));
        }
        Ok(t.to_string())
    }

    fn auth_status(&self) -> Result<String, String> {
        self.capture(&["auth", "status"], QUICK_TIMEOUT_S)
    }

    fn login(&self) -> Result<Login, String> {
        let mut cmd = self.command(&["auth", "login", "--claudeai"])?;
        let (r, w) = std::io::pipe().map_err(|e| format!("cannot make a pipe: {e}"))?;
        let w2 = w.try_clone().map_err(|e| format!("cannot copy a pipe: {e}"))?;
        cmd.stdin(Stdio::piped()).stdout(w).stderr(w2);
        let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", self.exe))?;
        drop(cmd); // closes this process's copies of the write end, so the reader sees the end of the output
        let stdin = child.stdin.take().expect("stdin was piped");
        Ok(Login { child: Arc::new(Mutex::new(child)), stdin: Arc::new(Mutex::new(Some(stdin))), out: Box::new(r) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn script(name: &str, body: &str) -> (ClaudeCli, PathBuf) {
        let d = crate::core::testutil::scratch(&format!("plan-claude-{name}"));
        let exe = d.join("claude");
        std::fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (ClaudeCli { exe: exe.display().to_string(), cwd: d.join("work") }, d)
    }

    #[test]
    fn the_answer_is_the_stdout_whatever_the_exit_code() {
        let (c, d) = script("out", "echo \"args: $*\"; echo ignored >&2; pwd >&2; exit 3");
        assert_eq!(c.capture(&["a", "b"], 10).unwrap(), "args: a b\n");
        assert!(d.join("work").is_dir(), "the working folder is made");
        let (c, _) = script("version", "echo '  2.1.0 (Claude Code)  '");
        assert_eq!(c.version().unwrap(), "2.1.0 (Claude Code)");
        let (c, _) = script("silent", "true");
        assert!(c.version().unwrap_err().contains("printed nothing"));
        let c = ClaudeCli { exe: "/nonexistent/claude".into(), cwd: d.join("work") };
        assert!(c.usage().unwrap_err().contains("/nonexistent/claude"));
    }

    #[test]
    fn a_call_with_no_answer_in_time_is_killed_with_its_helpers() {
        // the script leaves a helper that holds the output open, as a wrapper that starts a child would
        let (c, d) = script("slow", "echo $$ > pid; sleep 30 & echo $! > helper; wait");
        let t0 = Instant::now();
        assert_eq!(c.capture(&[], 1).unwrap_err(), "no answer in 1 s");
        assert!(t0.elapsed() < Duration::from_secs(10), "it waited {:?}", t0.elapsed());
        for f in ["pid", "helper"] {
            let pid = std::fs::read_to_string(d.join("work").join(f)).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists(), "{f} {} still runs", pid.trim());
        }
        // a process that ended but left a helper holding the output open is waited for until the time is up
        let (c, _) = script("helper", "sleep 30 & echo done");
        assert_eq!(c.capture(&[], 1).unwrap_err(), "no answer in 1 s");
    }
}
