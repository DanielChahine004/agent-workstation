//! A test server (`JOBRS_TEST_UNITS`) starts nothing from a background loop that leaves the PC: stand-in `claude`, `gh`, `ssh` and
//! `git` programs first on PATH write a line when called. A twin server that opts in (`JOBRS_TEST_OUTSIDE=claude,github`) shows that
//! the stand-ins are reached when the loops run, so the quiet server's empty log is not an empty test.

mod common;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Server {
    fn start(name: &str, outside: Option<&str>) -> Server {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("test_run_quiet").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["state", "bin", "home"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let log = dir.join("calls.log");
        for p in ["claude", "gh", "ssh", "git"] {
            let exe = dir.join("bin").join(p);
            std::fs::write(&exe, format!("#!/bin/sh\necho \"{p} $*\" >> '{}'\nexit 1\n", log.display())).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        c.args(["serve", "--port", "0"])
            .env("HOME", dir.join("home"))
            .env("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display()))
            .env("JOBS_STATE", dir.join("state"))
            .env("JOB_CONFIG", dir.join("config.toml"))
            .env("JOB_BACKUPS", dir.join("backups"))
            .env("JOB_BACKEND", "posix")
            .env("JOB_UPSTREAM_OWNER", "made-up-owner")
            .env("JOBRS_TEST_UNITS", "1")
            .env_remove("JOBRS_TEST_OUTSIDE")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(o) = outside {
            c.env("JOBRS_TEST_OUTSIDE", o);
        }
        let mut child = c.spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Server { child, port, log }
    }

    /// One status request: the server counts as watched, so the plan-usage poll is due.
    fn look(&self) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(s, "GET /api/status HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", self.port).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        assert!(raw.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&raw));
    }

    fn calls(&self) -> String {
        read(&self.log)
    }
}

fn read(p: &Path) -> String {
    match std::fs::read_to_string(p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => panic!("cannot read {}: {e}", p.display()),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_test_server_starts_no_claude_or_gh_from_its_loops() {
    let quiet = Server::start("quiet", None);
    let loud = Server::start("loud", Some("claude,github"));
    let t0 = Instant::now();
    loop {
        quiet.look();
        loud.look();
        let l = loud.calls();
        if l.contains("claude -p /usage") && l.contains("claude auth status") && l.contains("gh api graphql") {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "the opted-in server never made all three calls: {l:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
    // the quiet server started first and its loops have the same periods: one more round of the 5 s poll
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(7) {
        quiet.look();
        std::thread::sleep(Duration::from_millis(500));
    }
    let calls = quiet.calls();
    assert!(calls.lines().all(|l| l.starts_with("git ") && !l.contains("fetch") && !l.contains("ls-remote")), "the quiet server called out:\n{calls}");
}
