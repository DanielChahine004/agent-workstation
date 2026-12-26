//! Drives real Chrome through `workstation-helper vpn` against local stand-in pages (tests/vpn_pages/, served from 127.0.0.1 by this test),
//! with a stand-in link scheme (`f5-vpn-test`, registered for this test only under HKCU, removed after and checked gone), so nothing real
//! is opened or started. Windows only, `--ignored`, and built with the test switch for http pages:
//! `cargo test --features test-pages --test vpn_chrome -- --ignored --nocapture`. It needs Chrome (`WORKSTATION_HELPER_TEST_CHROME`, else
//! the usual install path) and takes about two minutes.
//!
//! The pages are hostile on purpose (spec_vpn_fix1.md): each scenario is one behaviour of a page, and checks what the helper must not do.
//! Everything is in a temp folder passed by `WORKSTATION_HELPER_VPN_DIR`; the real `%LOCALAPPDATA%\agent-workstation` is not touched.
#![cfg(all(windows, feature = "test-pages"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_workstation-helper");
const SCHEME: &str = "f5-vpn-test";
const TOKEN: &str = "00112233445566778899aabbccddeeff";
// the names the status line uses for a link handed to Windows (an earlier build called them connected / connected_at)
const HANDED: &str = "handed_over";
const AT: &str = "handed_over_at";

fn chrome() -> PathBuf {
    let p = PathBuf::from(std::env::var("WORKSTATION_HELPER_TEST_CHROME").unwrap_or_else(|_| r"C:\Program Files\Google\Chrome\Application\chrome.exe".into())); // fallback: the usual install path; the variable names another
    assert!(p.exists(), "Chrome not found at {}; set WORKSTATION_HELPER_TEST_CHROME", p.display());
    p
}

fn pages() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("vpn_pages")
}

/// Serves tests/vpn_pages on 127.0.0.1 (`{{PORT}}` in a page is its own port); returns the port.
fn serve() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || answer(s, port));
        }
    });
    port
}

fn answer(mut s: TcpStream, port: u16) {
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().trim_start_matches('/').to_string();
    let ok = !path.is_empty() && path.bytes().all(|b| b.is_ascii_lowercase() || b == b'.');
    let body = if ok { std::fs::read_to_string(pages().join(&path)).ok().map(|t| t.replace("{{PORT}}", &port.to_string())) } else { None };
    let reply = match body {
        Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len()),
        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
    };
    s.write_all(reply.as_bytes()).ok();
}

/// The part of vpn.toml the hostile-page rules need (the portal's origin, the sign-in origins, the allowed link hosts).
fn extra_config(port: u16) -> String {
    format!("portal_origin = 'http://127.0.0.1:{port}'\nsignin_origins = ['http://localhost:{port}']\nhandoff_hosts = ['vpn.test']\n")
}

struct Env {
    dir: PathBuf,
    mutex: String,
}

impl Env {
    fn new(name: &str, port: u16, start: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("winhelp-vpn-it-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            "chrome = '{}'\nstart_url = '{start}'\nbutton1 = 'Student VPN Tunnel'\nbutton2 = 'Start'\nhandoff_scheme = '{SCHEME}'\nheadless = true\n{}",
            chrome().display(),
            extra_config(port)
        );
        std::fs::write(dir.join("vpn.toml"), toml).unwrap();
        Env { dir, mutex: format!(r"Local\AgentWorkstationVpnIt{name}{}", std::process::id()) }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("WORKSTATION_HELPER_VPN_DIR", &self.dir).env("WORKSTATION_HELPER_VPN_MUTEX", &self.mutex);
        c
    }

    fn start_with(&self, token: &str) -> (i32, String, Duration) {
        let t = Instant::now();
        // `output` returns only when every copy of the pipe's write end is closed: a worker that inherited it would hold this up
        let o = self.cmd(&["vpn", "start", "--token", token]).output().unwrap();
        let el = t.elapsed();
        assert!(!String::from_utf8_lossy(&o.stdout).contains(token) && !String::from_utf8_lossy(&o.stderr).contains(token));
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap(), el)
    }

    fn start(&self) -> (i32, String, Duration) {
        std::fs::write(self.dir.join("vpn-token"), TOKEN).unwrap();
        self.start_with(TOKEN)
    }

    fn status(&self) -> String {
        let o = self.cmd(&["vpn", "status"]).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().to_string()
    }

    /// Waits for one of these states; returns the status line.
    fn wait_state(&self, want: &[&str], secs: u64) -> String {
        let t = Instant::now();
        loop {
            let s = self.status();
            if want.iter().any(|w| s.contains(&format!("\"state\":\"{w}\""))) {
                return s;
            }
            assert!(t.elapsed() < Duration::from_secs(secs), "none of {want:?} within {secs} s; last: {s}\nrecord:\n{}", self.record());
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    fn record(&self) -> String {
        std::fs::read_to_string(self.dir.join("helper").join("record.tsv")).unwrap_or_default() // fallback: a missing record reads as empty, in failure messages only
    }

    fn chrome_pid(&self) -> u32 {
        let r = self.record();
        let l = r.lines().find(|l| l.contains("VPN Chrome started (process ")).unwrap_or_else(|| panic!("no Chrome pid in the record:\n{r}"));
        l.split("(process ").nth(1).unwrap().trim_end_matches(')').parse().unwrap()
    }

    /// Every file the helper wrote (not Chrome's profile).
    fn all_text(&self) -> String {
        fn walk(p: &Path, out: &mut String) {
            for e in std::fs::read_dir(p).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    if p.file_name().unwrap() != "vpn-profile" {
                        walk(&p, out);
                    }
                } else {
                    out.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
                    out.push('\n');
                }
            }
        }
        let mut s = String::new();
        walk(&self.dir, &mut s);
        s
    }

    /// Ends the Chrome processes this test started (found by this test's own folder in their command line), by process id.
    fn end_chrome(&self) {
        let name = self.dir.file_name().unwrap().to_str().unwrap();
        let q = format!("Get-CimInstance Win32_Process -Filter \"Name='chrome.exe'\" | Where-Object {{ $_.CommandLine -like '*{name}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
        Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.end_chrome();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::remove_dir_all(&self.dir).ok(); // fallback: a leftover temp folder is harmless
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

fn scheme_key() -> String {
    format!(r"HKCU\Software\Classes\{SCHEME}")
}

fn scheme_exists() -> bool {
    Command::new("reg").args(["query", &scheme_key()]).output().unwrap().status.success()
}

/// Registers the stand-in scheme for this user. Its handler appends the link to `opened.txt` beside it. Removed on drop.
struct Scheme {
    key: String,
}

impl Scheme {
    fn register(handler_dir: &Path) -> Scheme {
        assert!(!scheme_exists(), "{} is already registered: not this test's", scheme_key());
        let key = scheme_key();
        std::fs::create_dir_all(handler_dir).unwrap();
        let handler = handler_dir.join("handler.cmd");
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

struct Ctx {
    port: u16,
    /// The folder of the stand-in handler and its log.
    shared: PathBuf,
}

impl Ctx {
    fn opened(&self) -> String {
        std::fs::read_to_string(self.shared.join("opened.txt")).unwrap_or_default() // fallback: nothing was opened if there is no log
    }
    fn reset_opened(&self) {
        std::fs::remove_file(self.shared.join("opened.txt")).ok(); // fallback: no log yet is the same as an empty one
    }
    fn url(&self, page: &str, query: &str) -> String {
        format!("http://127.0.0.1:{}/{page}?{query}", self.port)
    }
}

/// Runs a portal page with a behaviour (`m`), waits for the run to reach one of these states, returns the folder and the status line.
fn portal(c: &Ctx, name: &str, m: &str, page: &str, want: &[&str], secs: u64) -> (Env, String) {
    c.reset_opened();
    let e = Env::new(name, c.port, &c.url(page, m));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(want, secs);
    (e, s)
}

fn scenario_full(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("full", c.port, &c.url("tunnel.html", ""));
    assert_eq!(e.status(), format!(r#"{{"state":"idle","step":null,"since":0,"{AT}":null,"ends_at":null,"error":null,"do":null,"run":0}}"#));
    let (code, out, took) = e.start();
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\"state\":\"running\"") && out.contains("\"step\":\"open\"") && out.contains("\"run\":1"), "{out}");
    assert!(took < Duration::from_secs(3), "start took {took:?}: the worker held the pipe, or the start was slow");
    let s = e.wait_state(&[HANDED, "failed"], 90);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    let field = |k: &str| -> i64 { s.split(&format!("\"{k}\":")).nth(1).unwrap().split([',', '}']).next().unwrap().parse().unwrap() };
    assert_eq!(field("ends_at"), field(AT) + 36000, "{s}");
    wait_gone(e.chrome_pid(), 15);
    wait_no_workers(15);
    std::thread::sleep(Duration::from_secs(2)); // time for a second, uncancelled navigation to show up as a second log line
    let opened = c.opened();
    assert_eq!(opened.lines().count(), 1, "the link is opened once, by the helper only: {opened}");
    assert!(opened.starts_with(&format!("\"{SCHEME}://vpn.test/")), "{opened}");
    let rec = e.record();
    for step in ["open", "okta", "tunnel", "start", "client", "check"] {
        assert!(rec.contains(&format!("VPN step {step}:")), "{step} missing:\n{rec}");
    }
    assert!(rec.contains("VPN sign-in started (run 1)") && rec.contains("not checked"), "{rec}");
    let all = e.all_text();
    assert!(!all.contains(TOKEN) && !all.contains("token=abc") && !all.contains("server=test"), "a secret was kept:\n{all}");
    assert!(!e.dir.join("vpn-token").exists(), "the token file is deleted once read");
    let (code, out, _) = e.start();
    assert_eq!(code, 4, "{out}");
    assert!(out.contains("next start allowed in"), "{out}");
}

/// Fault 1: a link that would steer the client's command line, or name another host, is never handed to Windows.
fn scenario_bad_link(c: &Ctx, m: &str) {
    let (e, s) = portal(c, &format!("link-{m}"), m, "tunnel.html", &["failed", HANDED], 60);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(c.opened(), "", "a hostile link reached Windows: {}", c.opened());
    assert!(s.contains("\"state\":\"failed\"") && s.contains("\"step\":\"client\""), "{s}");
    let all = e.all_text();
    assert!(!all.contains("injected") && !all.contains("attacker"), "page text in the files:\n{all}");
}

/// Fault 2: buttons on another origin are not pressed.
fn scenario_other_origin(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("origin", c.port, &c.url("start.html", ""));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(c.opened(), "", "buttons were pressed on another origin");
    let s = e.status();
    assert!(!s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}");
}

/// Fault 2: a link requested by an iframe is not taken.
fn scenario_iframe(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("iframe", c.port, &c.url("tunnel.html", "iframe"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(c.opened(), "", "a link from an iframe was handed over");
    assert!(!e.status().contains(&format!("\"state\":\"{HANDED}\"")));
}

/// Fault 3: a page that breaks built-ins and throws text with a cookie and a link in it leaves no trace in the files, and does not stop the run.
fn scenario_leak(c: &Ctx) {
    let (e, s) = portal(c, "leak", "leak", "tunnel.html", &[HANDED, "failed"], 60);
    let all = e.all_text();
    assert!(!all.contains("PAGETEXT") && !all.contains("COOKIESECRET") && !all.contains("LINKSECRET"), "page text in the files:\n{all}");
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "the page's overrides stopped the run: {s}");
}

/// Fault 4: a password field that is `position:fixed`, or inside an open shadow root, stops the run; and fault 6: a refused start then
/// leaves the state as it was.
fn scenario_password(c: &Ctx, m: &str) {
    let (e, s) = portal(c, &format!("pw-{m}"), m, "tunnel.html", &["sign_in_needed", HANDED, "failed"], 60);
    assert!(s.contains("\"state\":\"sign_in_needed\""), "{s}");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(c.opened(), "", "the run went on past a password field");
    let before = std::fs::read(e.dir.join("vpn-state.json")).unwrap();
    // a start with a wrong token: refused, and the state file is the run's, not the refusal's
    std::fs::write(e.dir.join("vpn-token"), TOKEN).unwrap();
    let (code, out, _) = e.start_with("ffffffffffffffffffffffffffffffff");
    assert_eq!(code, 3, "{out}");
    assert_eq!(std::fs::read(e.dir.join("vpn-state.json")).unwrap(), before, "a refusal overwrote the state");
    assert!(e.status().contains("\"state\":\"sign_in_needed\""));
}

/// Fault 5: a page that floods history entries (so that Chrome may stop answering) does not leave Chrome behind: the run ends one way or
/// the other, and the Chrome the helper started is gone.
fn scenario_flood(c: &Ctx) {
    let (e, s) = portal(c, "flood", "flood", "tunnel.html", &[HANDED, "failed"], 90);
    wait_gone(e.chrome_pid(), 25);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")) || s.contains("\"state\":\"failed\""), "{s}");
    wait_no_workers(25);
}

/// The sign-in page on a sign-in origin: the run stops, Chrome stays open.
fn scenario_signin(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("signin", c.port, &format!("http://localhost:{}/signin.html", c.port));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", "failed"], 60);
    assert!(s.contains("sign in at the PC: the VPN page asked for a password"), "{s}");
    let pid = e.chrome_pid();
    std::thread::sleep(Duration::from_secs(2));
    assert!(running(pid), "Chrome was left open for the user");
    // end the Chrome this test started, by its process id; the worker then ends too
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    wait_gone(pid, 15);
    wait_no_workers(20);
}

/// Fault 7: a record that cannot be opened (held by another program) means no start.
fn scenario_no_record(c: &Ctx) {
    use std::os::windows::fs::OpenOptionsExt as _;
    let e = Env::new("norecord", c.port, &c.url("tunnel.html", ""));
    std::fs::create_dir_all(e.dir.join("helper")).unwrap();
    let held = std::fs::OpenOptions::new().create(true).append(true).share_mode(0).open(e.dir.join("helper").join("record.tsv")).unwrap();
    let (code, out, _) = e.start();
    drop(held);
    assert_eq!(code, 5, "a start with no record went ahead: {out}");
    assert!(out.contains("unrecorded"), "{out}");
    assert!(!e.dir.join("vpn-state.json").exists(), "a state was written for a run that was not recorded");
}

type Scenario = (&'static str, Box<dyn Fn(&Ctx)>);

#[test]
#[ignore = "drives real Chrome on this PC; run with --ignored and --features test-pages"]
fn real_chrome_against_hostile_pages() {
    let port = serve();
    let shared = std::env::temp_dir().join(format!("winhelp-vpn-it-handler-{}", std::process::id()));
    let scheme = Scheme::register(&shared);
    let c = Ctx { port, shared: shared.clone() };
    let scenarios: Vec<Scenario> = vec![
        ("full run, link opened once", Box::new(scenario_full)),
        ("fault 1: quote in the link", Box::new(|c| scenario_bad_link(c, "quote"))),
        ("fault 1: other host in the link", Box::new(|c| scenario_bad_link(c, "host"))),
        ("fault 2: buttons on another origin", Box::new(scenario_other_origin)),
        ("fault 2: link from an iframe", Box::new(scenario_iframe)),
        ("fault 3: page overrides and secrets", Box::new(scenario_leak)),
        ("fault 4/6: fixed password, refusal keeps state", Box::new(|c| scenario_password(c, "fixedpw"))),
        ("fault 4: password in a shadow root", Box::new(|c| scenario_password(c, "shadowpw"))),
        ("fault 5: history flood, Chrome gone", Box::new(scenario_flood)),
        ("sign-in origin password", Box::new(scenario_signin)),
        ("fault 7: record cannot be opened", Box::new(scenario_no_record)),
    ];
    let mut failed = Vec::new();
    for (name, f) in &scenarios {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&c)));
        match r {
            Ok(()) => println!("SCENARIO {name}: ok"),
            Err(p) => {
                let why = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                println!("SCENARIO {name}: FAILED: {}", why.lines().next().unwrap_or(""));
                failed.push(*name);
            }
        }
    }
    drop(scheme);
    assert!(!scheme_exists(), "{} is still registered after the test", scheme_key());
    std::fs::remove_dir_all(&shared).ok(); // fallback: a leftover temp folder is harmless
    assert!(failed.is_empty(), "scenarios failed: {failed:?}");
}
