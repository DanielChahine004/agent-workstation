//! Drives real Chrome through `workstation-helper vpn` against local stand-in pages (tests/vpn_pages/), with a stand-in link scheme
//! (`f5-vpn-test`, registered for this test only under HKCU and removed after), so nothing real is opened or started. Windows only,
//! and `--ignored`: it needs Chrome (`WORKSTATION_HELPER_TEST_CHROME`, else the usual install path) and takes about 30 s.
//! Everything is in a temp folder passed by `WORKSTATION_HELPER_VPN_DIR`; the real `%LOCALAPPDATA%\agent-workstation` is not touched.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_workstation-helper");
const SCHEME: &str = "f5-vpn-test";
const TOKEN: &str = "00112233445566778899aabbccddeeff";

fn chrome() -> PathBuf {
    let p = PathBuf::from(std::env::var("WORKSTATION_HELPER_TEST_CHROME").unwrap_or_else(|_| r"C:\Program Files\Google\Chrome\Application\chrome.exe".into())); // fallback: the usual install path; the variable names another
    assert!(p.exists(), "Chrome not found at {}; set WORKSTATION_HELPER_TEST_CHROME", p.display());
    p
}

fn file_url(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("vpn_pages").join(name);
    format!("file:///{}", p.display().to_string().replace('\\', "/"))
}

struct Env {
    dir: PathBuf,
    mutex: String,
}

impl Env {
    fn new(name: &str, page: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("winhelp-vpn-it-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!("chrome = '{}'\nstart_url = '{}'\nbutton1 = 'Student VPN Tunnel'\nbutton2 = 'Start'\nhandoff_scheme = '{SCHEME}'\nheadless = true\n", chrome().display(), file_url(page));
        std::fs::write(dir.join("vpn.toml"), toml).unwrap();
        Env { dir, mutex: format!(r"Local\AgentWorkstationVpnIt{name}{}", std::process::id()) }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("WORKSTATION_HELPER_VPN_DIR", &self.dir).env("WORKSTATION_HELPER_VPN_MUTEX", &self.mutex);
        c
    }

    fn start(&self) -> (i32, String, Duration) {
        std::fs::write(self.dir.join("vpn-token"), TOKEN).unwrap();
        let t = Instant::now();
        // `output` returns only when every copy of the pipe's write end is closed: a worker that inherited it would hold this up
        let o = self.cmd(&["vpn", "start", "--token", TOKEN]).output().unwrap();
        let el = t.elapsed();
        assert!(!String::from_utf8_lossy(&o.stdout).contains(TOKEN) && !String::from_utf8_lossy(&o.stderr).contains(TOKEN));
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap(), el)
    }

    fn status(&self) -> String {
        let o = self.cmd(&["vpn", "status"]).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    }

    fn wait_state(&self, want: &str, secs: u64) -> String {
        let t = Instant::now();
        loop {
            let s = self.status();
            if s.contains(&format!("\"state\":\"{want}\"")) {
                return s;
            }
            assert!(!s.contains("\"state\":\"failed\"") || want == "failed", "the run failed: {s}\nrecord:\n{}", self.record());
            assert!(t.elapsed() < Duration::from_secs(secs), "no state {want} within {secs} s; last: {s}\nrecord:\n{}", self.record());
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn record(&self) -> String {
        std::fs::read_to_string(self.dir.join("helper").join("record.tsv")).unwrap_or_default() // fallback: a missing record reads as empty in a failure message only
    }

    fn chrome_pid(&self) -> u32 {
        let r = self.record();
        let l = r.lines().find(|l| l.contains("VPN Chrome started (process ")).unwrap_or_else(|| panic!("no Chrome pid in the record:\n{r}"));
        let n = l.split("(process ").nth(1).unwrap().trim_end_matches(')');
        n.parse().unwrap()
    }

    fn all_text(&self) -> String {
        fn walk(p: &Path, out: &mut String) {
            for e in std::fs::read_dir(p).unwrap() {
                let p = e.unwrap().path();
                // Chrome's own profile is Chrome's; the helper's files are the rest
                if p.is_dir() {
                    if p.file_name().unwrap() != "vpn-profile" {
                        walk(&p, out);
                    }
                } else if !["opened.txt", "handler.cmd"].contains(&p.file_name().unwrap().to_str().unwrap()) {
                    // (the test's own stand-in handler and its log hold the link on purpose)
                    out.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
                    out.push('\n');
                }
            }
        }
        let mut s = String::new();
        walk(&self.dir, &mut s);
        s
    }
}

fn running(pid: u32) -> bool {
    let o = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\""))
}

fn wait_gone(pid: u32, secs: u64) {
    let t = Instant::now();
    while running(pid) {
        assert!(t.elapsed() < Duration::from_secs(secs), "process {pid} still runs after {secs} s");
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// How many `vpn run` workers of this test's own exe (by its path) are running.
fn workers() -> usize {
    let q = format!("(Get-CimInstance Win32_Process -Filter \"Name='workstation-helper.exe'\" | Where-Object {{ $_.ExecutablePath -eq '{EXE}' -and $_.CommandLine -match 'vpn run' }} | Measure-Object).Count");
    let o = Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or_else(|_| panic!("cannot count workers: {}", String::from_utf8_lossy(&o.stdout)))
}

fn wait_no_workers(secs: u64) {
    let t = Instant::now();
    while workers() > 0 {
        assert!(t.elapsed() < Duration::from_secs(secs), "a `vpn run` worker is still running after {secs} s");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Registers the stand-in scheme for this user and removes it on drop. Its handler appends the link to a file.
struct Scheme {
    key: String,
}

impl Scheme {
    fn register(dir: &Path) -> Scheme {
        let key = format!(r"HKCU\Software\Classes\{SCHEME}");
        let handler = dir.join("handler.cmd");
        std::fs::write(&handler, "@echo \"%~1\">>\"%~dp0opened.txt\"\r\n").unwrap();
        let reg = |args: &[&str]| {
            let o = Command::new("reg").arg("add").args(args).arg("/f").output().unwrap();
            assert!(o.status.success(), "reg add {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        reg(&[&key, "/ve", "/d", &format!("URL:{SCHEME}")]);
        reg(&[&key, "/v", "URL Protocol", "/d", ""]);
        reg(&[&format!(r"{key}\shell\open\command"), "/ve", "/d", &format!("\"{}\" \"%1\"", handler.display())]);
        Scheme { key }
    }
}

impl Drop for Scheme {
    fn drop(&mut self) {
        let o = Command::new("reg").args(["delete", &self.key, "/f"]).output().unwrap();
        assert!(o.status.success() || std::thread::panicking(), "reg delete: {}", String::from_utf8_lossy(&o.stderr));
    }
}

#[test]
#[ignore = "drives real Chrome on this PC; run with --ignored"]
fn real_chrome_through_every_step_and_the_password_stop() {
    // 1. the portal page: every step, the link handed to Windows, Chrome closed
    let e = Env::new("full", "tunnel.html");
    let _scheme = Scheme::register(&e.dir);
    assert_eq!(e.status(), r#"{"state":"idle","step":null,"since":0,"connected_at":null,"ends_at":null,"error":null,"do":null,"run":0}"#);
    let (code, out, took) = e.start();
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"state\":\"running\"") && out.contains("\"step\":\"open\"") && out.contains("\"run\":1"), "{out}");
    assert!(took < Duration::from_secs(3), "start took {took:?}: the worker held the pipe, or the start was slow");
    let s = e.wait_state("connected", 90);
    let field = |k: &str| -> i64 { s.split(&format!("\"{k}\":")).nth(1).unwrap().split([',', '}']).next().unwrap().parse().unwrap() };
    assert_eq!(field("ends_at"), field("connected_at") + 36000, "{s}");
    let pid = e.chrome_pid();
    wait_gone(pid, 15); // Chrome is closed at the end
    wait_no_workers(15); // and the worker has ended
    let opened = {
        let t = Instant::now();
        loop {
            let p = e.dir.join("opened.txt");
            if p.exists() {
                break std::fs::read_to_string(p).unwrap();
            }
            assert!(t.elapsed() < Duration::from_secs(15), "ShellExecute never ran the stand-in handler");
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    assert_eq!(opened.lines().count(), 1, "{opened}");
    assert!(opened.starts_with(&format!("\"{SCHEME}://example.invalid/")), "{opened}");
    let rec = e.record();
    for step in ["open", "okta", "tunnel", "start", "client", "check"] {
        assert!(rec.contains(&format!("VPN step {step}:")), "{step} missing:\n{rec}");
    }
    assert!(rec.contains("VPN sign-in started (run 1)") && rec.contains("not checked"), "{rec}");
    let all = e.all_text();
    assert!(!all.contains(TOKEN) && !all.contains("token=abc") && !all.contains("example.invalid"), "a secret was kept:\n{all}");
    assert!(!e.dir.join("vpn-token").exists(), "the token file is deleted once read");
    // a second start inside the gap
    let (code, out, _) = e.start();
    assert_eq!(code, 4, "{out}");
    assert!(out.contains("next start allowed in"), "{out}");

    // 2. the sign-in page: the run stops, Chrome stays open
    let e2 = Env::new("signin", "signin.html");
    let (code, out, _) = e2.start();
    assert_eq!(code, 0, "{out}");
    let s = e2.wait_state("sign_in_needed", 60);
    assert!(s.contains("sign in at the PC: the VPN page asked for a password"), "{s}");
    let pid = e2.chrome_pid();
    std::thread::sleep(Duration::from_secs(2));
    assert!(running(pid), "Chrome was left open for the user");
    assert!(e2.status().contains("sign_in_needed"));
    // end the Chrome this test started, by its process id
    // (its helper processes may end first, which taskkill reports as errors; what counts is that the process we started is gone)
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    wait_gone(pid, 15);
    wait_no_workers(15); // the worker ends when Chrome does
    std::fs::remove_dir_all(&e.dir).ok(); // fallback: a leftover temp folder is harmless
    std::fs::remove_dir_all(&e2.dir).ok(); // fallback: a leftover temp folder is harmless
}
