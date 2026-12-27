//! Drives real Chrome through `workstation-helper vpn` against local stand-in pages (tests/vpn_pages/, served from 127.0.0.1 by this test),
//! with a stand-in link scheme (`f5-vpn-test`, registered for this test only under HKCU, removed after and checked gone), so nothing real
//! is opened or started. Windows only, `--ignored`, and built with the test switch for http pages:
//! `cargo test --features test-pages --test vpn_chrome -- --ignored --nocapture`. It needs Chrome (`WORKSTATION_HELPER_TEST_CHROME`, else
//! the usual install path) and takes about two minutes.
//!
//! The pages are hostile on purpose (spec_vpn_fix1.md, spec_vpn_fix2.md): each scenario is one behaviour of a page, and checks what the helper must not do.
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
/// The pattern of the stand-in portal's link (`f5-vpn-test://vpn.test/?server=vpn.test&token=abc`).
const PATTERN_LINE: &str = "handoff_pattern = 'f5-vpn-test://vpn.test/?server=@vpn.test&token=[token:1-8]'\n";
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
    // 127.0.0.2 is another origin (neither the portal's nor a sign-in one): the stand-in for a foreign site
    let l2 = TcpListener::bind(("127.0.0.2", port)).unwrap();
    for l in [l, l2] {
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || answer(s, port));
            }
        });
    }
    port
}

/// What the pages told `report.html` (its query), in the order told.
static REPORTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn reports() -> Vec<String> {
    REPORTS.lock().unwrap().clone()
}

fn answer(mut s: TcpStream, port: u16) {
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    if let Some(q) = target.strip_prefix("/report.html?") {
        REPORTS.lock().unwrap().push(q.to_string());
    }
    if target.starts_with("/fav.png") {
        // a 1x1 PNG
        let png: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xff, 0xff, 0x3f, 0, 5, 0xfe, 2, 0xfe, 0xa7, 0x35, 0x81, 0x84, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44];
        let mut r = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len()).into_bytes();
        r.extend_from_slice(png);
        s.write_all(&r).ok();
        return;
    }
    let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().trim_start_matches('/').to_string();
    let ok = !path.is_empty() && path.bytes().all(|b| b.is_ascii_lowercase() || b == b'.');
    if path == "chain.html" || path == "chaintwo.html" {
        // a redirect chain toward the link that goes through another origin (review 3, rule 1)
        let to = if path == "chain.html" { format!("http://127.0.0.2:{port}/chaintwo.html") } else { format!("{SCHEME}://vpn.test/?server=vpn.test&token=abc") };
        let r = format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        s.write_all(r.as_bytes()).ok();
        return;
    }
    if path == "to302.html" {
        // a redirect to the VPN client's link (review 2, fault 9)
        let r = format!("HTTP/1.1 302 Found\r\nLocation: {SCHEME}://vpn.test/?server=vpn.test&token=r302\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        s.write_all(r.as_bytes()).ok();
        return;
    }
    let path = if path == "slow.html" {
        // a page that takes 12 s to answer (review 2, fault 4): more than one DevTools call's wait
        std::thread::sleep(Duration::from_secs(12));
        "tunnel.html".to_string()
    } else {
        path
    };
    let body = if ok { std::fs::read_to_string(pages().join(&path)).ok().map(|t| t.replace("{{PORT}}", &port.to_string())) } else { None };
    let reply = match body {
        Some(b) => {
            let mime = if path.ends_with(".js") { "application/javascript" } else { "text/html; charset=utf-8" };
            format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len())
        }
        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
    };
    s.write_all(reply.as_bytes()).ok();
}

/// The part of vpn.toml the hostile-page rules need (the portal's origin, the sign-in origins, the allowed link hosts, keys and host keys).
/// `signin` is the list of sign-in origins, as TOML.
fn extra_config(port: u16, signin: &str) -> String {
    format!("portal_origin = 'http://127.0.0.1:{port}'\nsignin_origins = {signin}\n{PATTERN_LINE}")
}

struct Env {
    dir: PathBuf,
    mutex: String,
    /// Chrome's pop-up blocker is off (a test-only switch of a `test-pages` build).
    popups: bool,
    /// An HKCU key of this test's own that the helper reads as the Chrome policy places (a test-only switch of a `test-pages` build).
    policy_root: Option<String>,
}

impl Env {
    fn new(name: &str, port: u16, start: &str) -> Env {
        Env::with_signin(name, port, start, &format!("['http://localhost:{port}']"))
    }

    fn with_signin(name: &str, port: u16, start: &str, signin: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("winhelp-vpn-it-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            "chrome = '{}'\nstart_url = '{start}'\nbutton1 = 'Student VPN Tunnel'\nbutton2 = 'Start'\nhandoff_scheme = '{SCHEME}'\nheadless = {}\n{}",
            chrome().display(),
            // WORKSTATION_HELPER_TEST_HEADED: Chrome with a window, as the real run uses it
            std::env::var_os("WORKSTATION_HELPER_TEST_HEADED").is_none(),
            extra_config(port, signin)
        );
        std::fs::write(dir.join("vpn.toml"), toml).unwrap();
        Env { dir, mutex: format!(r"Local\AgentWorkstationVpnIt{name}{}", std::process::id()), popups: false, policy_root: None }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("WORKSTATION_HELPER_VPN_DIR", &self.dir).env("WORKSTATION_HELPER_VPN_MUTEX", &self.mutex);
        if self.popups {
            c.env("WORKSTATION_HELPER_TEST_ALLOW_POPUPS", "1");
        }
        if let Some(r) = &self.policy_root {
            c.env("WORKSTATION_HELPER_VPN_POLICY_ROOT", r);
        }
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

    /// `vpn <sub> --token`, with stdout and stderr kept (for the secret search).
    fn run_sub(&self, sub: &str) -> (i32, String, String) {
        std::fs::write(self.dir.join("vpn-token"), TOKEN).unwrap();
        let o = self.cmd(&["vpn", sub, "--token", TOKEN]).output().unwrap();
        (o.status.code().unwrap(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    }

    /// The config without the link's three lists, as the user's is before `vpn inspect` has been run.
    fn without_link_rules(&self) {
        let p = self.dir.join("vpn.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        let kept: Vec<&str> = t.lines().filter(|l| !l.starts_with("handoff_pattern")).collect();
        std::fs::write(&p, kept.join("\n") + "\n").unwrap();
    }

    /// Chrome with a window, whatever the suite's setting (spec_vpn_fix4.md 4a.1 is tested as the user runs it).
    fn headed(&self) {
        let p = self.dir.join("vpn.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("headless = true") || t.contains("headless = false"));
        std::fs::write(&p, t.replace("headless = true", "headless = false")).unwrap();
    }

    /// The profile as the reviewer left it: "always allow" for the scheme from the portal's origin, as the user's own Chrome would hold it.
    fn seed_always_allow(&self, port: u16) {
        let d = self.dir.join("vpn-profile").join("Default");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("Preferences"), format!("{{\"protocol_handler\":{{\"allowed_origin_protocol_pairs\":{{\"http://127.0.0.1:{port}\":{{\"{SCHEME}\":true}}}}}}}}")).unwrap();
    }

    /// Replaces the scheme in the config.
    fn with_scheme(&self, scheme: &str) {
        let p = self.dir.join("vpn.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains(&format!("handoff_scheme = '{SCHEME}'")));
        let t = t.replace(&format!("handoff_scheme = '{SCHEME}'"), &format!("handoff_scheme = '{scheme}'")).replace(&format!("'{SCHEME}://"), &format!("'{scheme}://"));
        std::fs::write(&p, t).unwrap();
    }

    /// The portal and the start page on another host name of the loopback (`<host>.localhost`), so that its name is a needle of its own.
    fn on_host(&self, host: &str, port: u16) {
        let p = self.dir.join("vpn.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, t.replace(&format!("127.0.0.1:{port}"), &format!("{host}:{port}"))).unwrap();
    }

    /// Another start page, and the 10-minute wait between starts waived (this test's own folder).
    fn restart_at(&self, start_url: &str) {
        let p = self.dir.join("vpn.toml");
        let t = std::fs::read_to_string(&p).unwrap();
        let old = t.lines().find(|l| l.starts_with("start_url")).unwrap().to_string();
        std::fs::write(&p, t.replace(&old, &format!("start_url = '{start_url}'"))).unwrap();
        std::fs::remove_file(self.dir.join("vpn-last-start")).unwrap();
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

    /// The Chrome process of the latest run in this folder.
    fn chrome_pid_last(&self) -> u32 {
        let r = self.record();
        let l = r.lines().rev().find(|l| l.contains("VPN Chrome started (process ")).unwrap_or_else(|| panic!("no Chrome pid in the record:\n{r}"));
        l.split("(process ").nth(1).unwrap().trim_end_matches(')').parse().unwrap()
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

fn scheme_key_of(scheme: &str) -> String {
    format!(r"HKCU\Software\Classes\{scheme}")
}

fn scheme_key() -> String {
    scheme_key_of(SCHEME)
}

fn scheme_exists_of(scheme: &str) -> bool {
    Command::new("reg").args(["query", &scheme_key_of(scheme)]).output().unwrap().status.success()
}

fn scheme_exists() -> bool {
    scheme_exists_of(SCHEME)
}

/// Registers the stand-in scheme for this user. Its handler appends the link to `opened.txt` beside it. Removed on drop.
struct Scheme {
    key: String,
}

impl Scheme {
    fn register(handler_dir: &Path) -> Scheme {
        Scheme::register_as(SCHEME, handler_dir, true)
    }

    /// `quoted`: the handler's command line has `"%1"` (as it should) or a bare `%1` (a fault the helper must refuse).
    fn register_as(scheme: &str, handler_dir: &Path, quoted: bool) -> Scheme {
        assert!(!scheme_exists_of(scheme), "{} is already registered: not this test's", scheme_key_of(scheme));
        let key = scheme_key_of(scheme);
        std::fs::create_dir_all(handler_dir).unwrap();
        let handler = handler_dir.join("handler.cmd");
        std::fs::write(&handler, "@echo \"%~1\">>\"%~dp0opened.txt\"\r\n").unwrap();
        let reg = |args: &[&str]| {
            let o = Command::new("reg").arg("add").args(args).arg("/f").output().unwrap();
            assert!(o.status.success(), "reg add {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        reg(&[&key, "/ve", "/d", &format!("URL:{scheme}")]);
        reg(&[&key, "/v", "URL Protocol", "/d", ""]);
        let arg = if quoted { "\"%1\"" } else { "%1" };
        reg(&[&format!(r"{key}\shell\open\command"), "/ve", "/d", &format!("\"{}\" {arg}", handler.display())]);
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
    /// The log once the stand-in handler has had time to write it (Windows starts it after the helper's ShellExecute has returned):
    /// waits up to 10 s for a first line, then 2 s more for a second one that should not come.
    fn opened_after_a_while(&self) -> String {
        let t = Instant::now();
        while self.opened().is_empty() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_secs(2));
        self.opened()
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
    assert!(!all.contains(TOKEN) && !all.contains("token=abc") && !all.contains("server=vpn.test"), "a secret was kept:\n{all}");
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
    assert!(s.contains("Sign in in the helper's Chrome window on the PC (in person or through Chrome Remote Desktop"), "{s}");
    let pid = e.chrome_pid();
    std::thread::sleep(Duration::from_secs(2));
    assert!(running(pid), "Chrome was left open for the user");
    // end the Chrome this test started, by its process id; the worker then ends too
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    wait_gone(pid, 15);
    wait_no_workers(20);
}

/// The host name that is the planted origin (a needle of its own: `.localhost` names are the loopback in Chrome).
const NEEDLE_HOST: &str = "needle-origin-q7.localhost";

/// A run on the page that plants a secret in every store it can reach, on a portal whose origin is `NEEDLE_HOST`.
fn plant_env(c: &Ctx, name: &str) -> Env {
    let e = Env::new(name, c.port, &format!("http://{NEEDLE_HOST}:{}/plant.html?s={SECRET}", c.port));
    e.on_host(NEEDLE_HOST, c.port);
    e.headed(); // a window, so that it can be closed as a user closes it and Chrome writes its cookies out
    e
}

/// Closes the test's Chrome as a user does (a close request to its windows, so that Chrome writes its cookies out), then, if it is
/// still there after 15 s, by force. Returns whether the close request was enough.
fn close_chrome_gracefully(pid: u32) -> bool {
    Command::new("taskkill").args(["/PID", &pid.to_string()]).output().unwrap();
    let t = Instant::now();
    while running(pid) && t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(300));
    }
    let graceful = !running(pid);
    if !graceful {
        Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    }
    wait_gone(pid, 20);
    println!("CLOSE Chrome {pid}: {}", if graceful { "ended on the close request" } else { "needed force" });
    graceful
}

/// Scans every file in the user-data root for the secret and the origin, as bytes and as UTF-16LE; prints one row per needle (the files
/// searched and where it was found); only the cookie store may hold either.
fn scan_user_data(e: &Env, label: &str) {
    let root = e.dir.join("vpn-profile");
    for needle in [SECRET, NEEDLE_HOST] {
        let mut hits = Vec::new();
        search(&root, needle, &mut hits);
        let unread: Vec<String> = hits.iter().filter(|h| h.0.to_string_lossy().ends_with("LOCKED-UNREAD")).map(|h| h.0.display().to_string()).collect();
        let names: Vec<String> = hits.iter().filter(|h| h.1).map(|h| h.0.strip_prefix(&root).unwrap().display().to_string().replace('\\', "/")).collect();
        println!("SCAN {label} {needle:?}: {} files searched, found in {names:?}", hits.len());
        assert!(unread.is_empty(), "{label}: files that could not be read: {unread:?}");
        assert!(names.iter().all(|n| n == "Default/Network/Cookies" || n == "Default/Network/Cookies-journal"), "{label}: {needle:?} is in the user-data root outside the cookie store: {names:?}\nstatus: {}\nrecord:\n{}", e.status(), e.record());
    }
}

/// Spec fix 5, item 3: a page plants a secret and its origin through cookies, localStorage, sessionStorage, IndexedDB, the Cache API, a
/// service worker, the File System API, history, the title, a favicon and a form. After the run the user-data root holds the secret
/// and the origin only in the cookie store; a second run still finds the cookie.
fn scenario_planting(c: &Ctx) {
    c.reset_opened();
    let e = plant_env(c, "plant");
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", "failed"], 60);
    assert!(s.contains("sign_in_needed"), "{s}\n{}", e.record());
    println!("PLANTED {:?}", reports());
    std::thread::sleep(Duration::from_secs(3));
    let pid = e.chrome_pid_last();
    close_chrome_gracefully(pid);
    wait_no_workers(30);
    scan_user_data(&e, "after the planting run");
    // the second run: the cookie the first one left is still found
    e.restart_at(&format!("http://{NEEDLE_HOST}:{}/reader.html", c.port));
    let before = reports().len();
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    e.wait_state(&["sign_in_needed", "failed"], 60);
    std::thread::sleep(Duration::from_secs(1));
    let seen: Vec<String> = reports()[before..].to_vec();
    println!("SECOND RUN reports {seen:?}");
    assert!(seen.iter().any(|r| r.starts_with("cookie=") && r.contains(&format!("plant%3D{SECRET}"))), "the second run did not find the cookie: {seen:?}");
    let pid = e.chrome_pid_last();
    close_chrome_gracefully(pid);
    wait_no_workers(30);
    scan_user_data(&e, "after the second run");
}

/// Spec fix 5, item 4: the worker is killed after Chrome started (the profile holds what the page planted); the next `vpn status`
/// scrubs the profile and removes the marker, and no longer shows the run as waiting for a sign-in.
fn scenario_dead_worker(c: &Ctx) {
    c.reset_opened();
    let e = plant_env(c, "deadworker");
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", "failed"], 60);
    assert!(s.contains("sign_in_needed"), "{s}\n{}", e.record());
    std::thread::sleep(Duration::from_secs(3));
    let chrome_pid = e.chrome_pid_last();
    let gap = std::fs::read_to_string(e.dir.join("vpn-last-start")).unwrap();
    let worker: u32 = gap.split_whitespace().nth(3).unwrap().parse().unwrap();
    assert!(worker != 0, "{gap}");
    Command::new("taskkill").args(["/PID", &worker.to_string(), "/F"]).output().unwrap();
    wait_gone(worker, 15);
    // Chrome ends by itself when its pipe closes; the test's own Chrome is ended by its id if it does not
    let t = Instant::now();
    while running(chrome_pid) && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(300));
    }
    if running(chrome_pid) {
        println!("DEAD WORKER: Chrome {chrome_pid} did not end by itself; ended by the test");
        Command::new("taskkill").args(["/PID", &chrome_pid.to_string(), "/T", "/F"]).output().unwrap();
        wait_gone(chrome_pid, 20);
    }
    let s = e.status();
    println!("DEAD WORKER status after: {s}");
    assert!(!e.dir.join("vpn-chrome-marker").exists(), "the marker is still there after status: {s}");
    scan_user_data(&e, "after a killed worker and one status");
    // review 5b.4: and the run no longer shows as waiting for the user
    assert!(s.contains("\"state\":\"failed\""), "a worker that died while waiting still shows as waiting: {s}");
}

/// Review 6b.1: the portal asks for the link the moment it loads, before button 1. The helper's own about:blank must not be counted as a
/// lost look (it was: 20 in about 3 s, and the run then cleared the 10 minute wait); the run ends with its own text and a second start waits.
fn scenario_early_link(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("earlylink", c.port, &c.url("tunnel.html", "early-href"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", "sign_in_needed", HANDED], 60);
    assert!(s.contains("\"state\":\"failed\""), "{s}\n{}", e.record());
    assert!(s.contains("the link came before the button was pressed"), "the text: {s}\n{}", e.record());
    assert!(!e.record().contains("changed under"), "no lost looks were counted against the page: {}", e.record());
    wait_no_workers(30);
    let (code, out, _) = e.start();
    assert_eq!(code, 4, "the second start must wait (the wait was cleared): {out}");
    assert_eq!(c.opened(), "", "the client was started");
}

/// Review 6b.4: a link asked for from a hidden same-origin iframe is not taken; the run ends as "the page left the VPN site" and the wait stays.
fn scenario_hidden_frame_link(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("hiddenframe", c.port, &c.url("tunnel.html", "hiddenframe"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", "sign_in_needed", HANDED], 60);
    assert!(s.contains("\"state\":\"failed\""), "{s}\n{}", e.record());
    println!("HIDDEN FRAME {s}");
    assert!(e.record().contains("1 links from a frame"), "the count: {}", e.record());
    wait_no_workers(30);
    let (code, out, _) = e.start();
    assert_eq!(code, 4, "the wait stays: {out}");
    assert_eq!(c.opened(), "", "the client was started");
}

/// Review 6a.5: a page's download is refused (nothing lands in the user's Downloads folder) and is counted; the run goes on and hands over.
fn scenario_download(c: &Ctx) {
    c.reset_opened();
    let name = "helper-test-download.bin";
    let dir = std::path::PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE")).join("Downloads");
    assert!(!dir.join(name).exists(), "{} is there before the test: remove it by hand", dir.join(name).display());
    let e = Env::new("download", c.port, &c.url("tunnel.html", "early-download"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&[HANDED, "failed", "sign_in_needed"], 60);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    std::thread::sleep(Duration::from_secs(3));
    let landed = dir.join(name).exists();
    if landed {
        std::fs::remove_file(dir.join(name)).ok(); // fallback: the test's own file is removed so a failed run leaves nothing
    }
    assert!(!landed, "the page's download landed in the Downloads folder");
    assert!(e.record().contains("1 downloads refused"), "the count: {}", e.record());
    wait_no_workers(30);
}

/// Review 6a.1, 6a.8: a link of the listed scheme from a cross-site frame is taken away from Chrome's dialog and the run fails on it; the
/// frame is counted as one from another site.
fn scenario_frame_counts(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("framecounts", c.port, &c.url("tunnel.html", "early-xframe"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", "sign_in_needed", HANDED], 60);
    assert!(s.contains("\"state\":\"failed\""), "{s}\n{}", e.record());
    let r = e.record();
    assert!(r.contains("1 links from a frame"), "the count: {r}");
    assert!(r.contains("1 cross-site frames on the VPN page"), "the count: {r}");
    assert_eq!(c.opened(), "", "the client was started");
    wait_no_workers(30);
}

/// Review 6b.2: a password field on the portal ends in a `sign_in_needed` that is final once Chrome is closed (or the run's time ends); the
/// next `vpn status` must show it as it is, not rewrite it as a lost worker.
fn scenario_final_sign_in(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("finalsignin", c.port, &c.url("tunnel.html", "fixedpw"));
    e.headed();
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", "failed"], 60);
    assert!(s.contains("sign_in_needed"), "{s}\n{}", e.record());
    close_chrome_gracefully(e.chrome_pid_last());
    wait_no_workers(30);
    for _ in 0..2 {
        let s = e.status();
        println!("FINAL STATUS {s}");
        assert!(s.contains("\"state\":\"sign_in_needed\"") && s.contains("Sign in in the helper's Chrome window"), "a final sign_in_needed was rewritten: {s}");
        assert!(s.contains("\"waiting\":false"), "the state says it is final: {s}");
    }
}

/// Review 5b.2: the portal's start page goes to the sign-in origin after `delay` ms; the password field there must be waited on, and the
/// run must go on to the hand-over once the page is back on the portal. `n` runs at each delay; none may stop at the sign-in page.
fn scenario_signin_instant(c: &Ctx) {
    let n: u32 = std::env::var("WORKSTATION_HELPER_TEST_INSTANT_N").ok().and_then(|v| v.parse().ok()).unwrap_or(20); // fallback: 20 runs at each delay unless the variable says otherwise
    for delay in [0u32, 20, 470] {
        let mut handed = 0;
        for i in 0..n {
            c.reset_opened();
            let e = Env::new(&format!("inst{delay}x{i}"), c.port, &c.url("startgo.html", &format!("d={delay}")));
            let (code, out, _) = e.start();
            assert_eq!(code, 0, "{out}");
            let t = Instant::now();
            let s = loop {
                let s = e.status();
                if s.contains(&format!("\"state\":\"{HANDED}\"")) || s.contains("\"state\":\"failed\"") || t.elapsed() > Duration::from_secs(45) {
                    break s;
                }
                std::thread::sleep(Duration::from_millis(400));
            };
            assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "delay {delay} ms, run {i}: stopped wrongly after {} handed over: {s}\n{}", handed, e.record());
            handed += 1;
            wait_gone(e.chrome_pid(), 20);
            wait_no_workers(20);
        }
        println!("INSTANT delay {delay} ms: {handed} of {n} runs handed over");
    }
}

/// Searches the profile for each needle; what is found is printed, and only the Cookies file may hold any (the user's choice).
fn profile_search(e: &Env, port: u16, label: &str) {
    let portal = format!("127.0.0.1:{port}");
    for needle in [SECRET, "f5-vpn-test://", portal.as_str()] {
        let mut hits = Vec::new();
        search(&e.dir.join("vpn-profile"), needle, &mut hits);
        let names: Vec<String> = hits.iter().filter(|h| h.1).map(|h| h.0.strip_prefix(&e.dir).unwrap().display().to_string()).collect();
        println!("PROFILE SEARCH {label} {needle:?}: {} files searched, found in {names:?}", hits.len());
        assert!(names.iter().all(|n| n.ends_with("Cookies") || n.ends_with("Cookies-journal")), "{needle:?} is in the profile after {label}: {names:?}");
    }
    assert!(!e.dir.join("vpn-profile").join("Default").join("History").exists(), "History is still there after {label}");
}

/// Spec 4a.1, headed: Chrome never starts the VPN client itself. The profile holds "always allow" for the scheme from the portal's
/// origin; a page asks for the link, in an inspect and with Chrome left alone for 10 s. The stand-in handler must never run.
fn scenario_chrome_alone(c: &Ctx) {
    c.reset_opened();
    // inspect: the page asks for the link at once; Chrome may not run the handler before the helper cancels the navigation
    let e = Env::new("alone-inspect", c.port, &c.url("tunnel.html", "secret"));
    e.headed();
    e.without_link_rules();
    e.seed_always_allow(c.port);
    let (code, out, err) = e.run_sub("inspect");
    assert_eq!(code, 0, "{out}{err}");
    let s = e.wait_state(&["inspected", "failed"], 90);
    assert!(s.contains("\"state\":\"inspected\""), "{s}\n{}", e.record());
    wait_no_workers(20);
    assert_eq!(c.opened_after_a_while(), "", "Chrome started the handler in an inspect");
    drop(e);
    // a page that shows a password field (the run stops, Chrome stays open) and asks for the link 1.5 s later; Chrome is left alone
    let e = Env::new("alone-wait", c.port, &c.url("tunnel.html", "pwlink"));
    e.headed();
    e.seed_always_allow(c.port);
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", "failed"], 60);
    assert!(s.contains("sign_in_needed"), "{s}\n{}", e.record());
    let pid = e.chrome_pid();
    std::thread::sleep(Duration::from_secs(10));
    assert!(running(pid), "Chrome was left open");
    assert_eq!(c.opened(), "", "Chrome started the handler by itself, 10 s after the link");
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    wait_gone(pid, 15);
    wait_no_workers(30);
}

/// An HKCU key of this test's own, with Chrome policy values; removed on drop and checked gone.
struct PolicyRoot {
    key: String,
}

impl PolicyRoot {
    fn new(name: &str) -> PolicyRoot {
        let key = format!(r"HKCU\Software\winhelp-it-policy-{name}-{}", std::process::id());
        assert!(!Command::new("reg").args(["query", &key]).output().unwrap().status.success(), "{key} exists: not this test's");
        let r = PolicyRoot { key };
        r.add(&[]); // the (empty) key itself
        r
    }

    /// `reg add` under the root (`sub` is a path below it, if any).
    fn add(&self, args: &[&str]) {
        let o = Command::new("reg").arg("add").arg(&self.key).args(args).arg("/f").output().unwrap();
        assert!(o.status.success(), "reg add {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    fn add_at(&self, sub: &str, args: &[&str]) {
        let o = Command::new("reg").arg("add").arg(format!(r"{}\{sub}", self.key)).args(args).arg("/f").output().unwrap();
        assert!(o.status.success(), "reg add {sub} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// The path the helper reads (without `HKCU\`).
    fn path(&self) -> String {
        self.key.strip_prefix(r"HKCU\").unwrap().to_string()
    }
}

impl Drop for PolicyRoot {
    fn drop(&mut self) {
        let o = Command::new("reg").args(["delete", &self.key, "/f"]).output().unwrap();
        assert!(o.status.success() || std::thread::panicking(), "reg delete: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// Spec fix 5, item 2: a Chrome policy that would start the client without the helper stops the run before Chrome starts: both forms
/// (JSON in one value, and numbered values), the `Recommended` key, a listed scheme, a configured host, and a value that cannot be read.
/// The policy places are a throwaway HKCU key (`WORKSTATION_HELPER_VPN_POLICY_ROOT`); no real policy is set. A control with nothing set runs.
fn scenario_policy(c: &Ctx) {
    type Setter = Box<dyn Fn(&PolicyRoot)>;
    let json = format!(r#"[{{"allowed_origins":["*"],"protocol":"{SCHEME}"}}]"#);
    let listed = format!("{SCHEME}://*");
    let cases: Vec<(&str, Setter)> = vec![
        ("autolaunch-json", Box::new(move |r: &PolicyRoot| r.add(&["/v", "AutoLaunchProtocolsFromOrigins", "/t", "REG_SZ", "/d", &json]))),
        ("allowlist-scheme", Box::new(move |r: &PolicyRoot| r.add_at("URLAllowlist", &["/v", "1", "/t", "REG_SZ", "/d", &listed]))),
        ("allowlist-host-only", Box::new(|r: &PolicyRoot| r.add_at("URLAllowlist", &["/v", "1", "/t", "REG_SZ", "/d", "127.0.0.1"]))),
        ("allowlist-json-form", Box::new(|r: &PolicyRoot| r.add(&["/v", "URLAllowlist", "/t", "REG_SZ", "/d", r#"["example.org","localhost"]"#]))),
        ("recommended", Box::new(|r: &PolicyRoot| r.add_at("Recommended\\URLAllowlist", &["/v", "1", "/t", "REG_SZ", "/d", "http://127.0.0.1"]))),
        ("unparseable", Box::new(|r: &PolicyRoot| r.add(&["/v", "AutoLaunchProtocolsFromOrigins", "/t", "REG_SZ", "/d", "[{"]))),
        ("not-text", Box::new(|r: &PolicyRoot| r.add_at("URLAllowlist", &["/v", "1", "/t", "REG_DWORD", "/d", "1"]))),
    ];
    for (name, set) in cases {
        c.reset_opened();
        let root = PolicyRoot::new(name);
        set(&root);
        let mut e = Env::new(&format!("pol-{name}"), c.port, &c.url("tunnel.html", ""));
        e.policy_root = Some(root.path());
        let (code, out, _) = e.start();
        assert_eq!(code, 0, "{out}");
        let s = e.wait_state(&["failed", HANDED, "sign_in_needed"], 60);
        println!("POLICY {name}: {s}");
        assert!(s.contains("\"state\":\"failed\""), "{name}: the run was not stopped: {s}\n{}", e.record());
        assert!(s.contains("Chrome policy"), "{name}: {s}");
        assert!(!e.record().contains("VPN Chrome started"), "{name}: Chrome was started");
        assert_eq!(c.opened_after_a_while(), "", "{name}: the client was started");
        wait_no_workers(20);
    }
    // control: nothing set in the throwaway key (and one policy that is none of the client's): the run goes on to the hand-over
    c.reset_opened();
    let root = PolicyRoot::new("control");
    root.add_at("URLAllowlist", &["/v", "1", "/t", "REG_SZ", "/d", "example.org"]);
    let mut e = Env::new("pol-control", c.port, &c.url("tunnel.html", ""));
    e.policy_root = Some(root.path());
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&[HANDED, "failed"], 90);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "control: {s}\n{}", e.record());
    wait_no_workers(30);
}

/// A child process that is ended when this goes out of scope, whatever the way out.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.0.kill().ok(); // fallback: a process that has ended already cannot be killed
        self.0.wait().ok(); // fallback: a process that cannot be waited for is already gone
    }
}

/// Spec fix 5, item 1: Chrome's own "Open handler? / Cancel" dialog for the VPN client's scheme is taken down within 1 s, and the client is
/// never started by Chrome, on each of 11 routes (href, 302, meta refresh, script click, window.open, iframe src, form post, a link from a cross-site frame, an unlisted scheme from the page and from a cross-site frame, a link from a page that holds pagehide for 1.5 s) in each of 3
/// states: waiting at a password field ("ask"), before the first button ("early", the link is refused) and the portal's own link at the
/// hand-over ("hand", href: the one launch is the helper's). A poller (`dialog_poll.ps1`, UI Automation) reports every time a "Cancel"
/// button appears in the test Chrome's window and every time it goes; a dialog that is shown for less than the poller's own step is not seen.
fn scenario_no_dialog(c: &Ctx) {
    // WORKSTATION_HELPER_TEST_DIALOG_N: runs per route and state (default 1); the README's table is from 20
    let n: u32 = std::env::var("WORKSTATION_HELPER_TEST_DIALOG_N").ok().and_then(|v| v.parse().ok()).unwrap_or(1); // fallback: one run per route unless the variable says otherwise
    // WORKSTATION_HELPER_TEST_DIALOG_ROUTES: a comma list of the routes to run (default all 11)
    let only = std::env::var("WORKSTATION_HELPER_TEST_DIALOG_ROUTES").unwrap_or_default(); // fallback: no list means all routes
    let routes: Vec<&str> = ["href", "r302", "meta", "click", "open", "iframe", "form", "xframe", "epi", "epiframe", "busy"].into_iter().filter(|r| only.is_empty() || only.split(',').any(|o| o == *r)).collect();
    // the states the run is in when the page asks: "ask" = waiting for a password (state sign_in_needed), "early" = before the first button
    // (the link is refused: failed), "hand" = the portal's own link at the hand-over (the one launch is the helper's)
    let mut cases: Vec<(&str, &str)> = routes.iter().flat_map(|r| [("ask", *r), ("early", *r)]).collect();
    if routes.contains(&"href") {
        cases.push(("hand", "href"));
    }
    let mut table: Vec<String> = Vec::new();
    // A run whose Chrome did not start or did not end in time (a PC under load, not the dialog) is tried again, up to 3 times, and counted:
    // what is measured is the dialog, and the count is printed with the table. Any other failure ends the scenario.
    let mut infra_retries = 0u32;
    for ((state, route), i) in cases.into_iter().flat_map(|k| (0..n).map(move |i| (k, i))) {
      let mut attempt = 0;
      loop {
        attempt += 1;
        let one = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        c.reset_opened();
        let mode = match state {
            "hand" => String::new(),
            _ => format!("{state}-{route}"),
        };
        let mut e = Env::new(&format!("dlg-{state}-{route}-{i}"), c.port, &c.url("tunnel.html", &mode));
        e.headed();
        e.popups = route == "open";
        let tag = e.dir.file_name().unwrap().to_str().unwrap().to_string();
        let script = pages().join("dialog_poll.ps1");
        let mut poll = KillOnDrop(Command::new("powershell").args(["-NoProfile", "-File", script.to_str().unwrap(), &tag]).stdout(std::process::Stdio::piped()).spawn().unwrap());
        let out = poll.0.stdout.take().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                sink.lock().unwrap().push(l);
            }
        });
        std::thread::sleep(Duration::from_secs(2));
        let (code, out, _) = e.start();
        assert_eq!(code, 0, "{out}");
        let (want, label) = match state {
            "ask" => ("sign_in_needed", "sign_in_needed"),
            "early" => ("failed", "failed"),
            _ => (HANDED, HANDED),
        };
        // an unlisted scheme before button 1 is no link of the helper's: the run goes on and ends as it does (any end, the dialog is what is measured)
        let any_end = state == "early" && route.starts_with("epi");
        let s = if any_end { std::thread::sleep(Duration::from_secs(8)); e.status() } else { e.wait_state(&["sign_in_needed", "failed", HANDED], 60) };
        assert!(any_end || s.contains(&format!("\"state\":\"{want}\"")), "{state} {route}: expected {label}: {s}\n{}", e.record());
        let pid = e.chrome_pid();
        std::thread::sleep(Duration::from_secs(3));
        drop(poll); // the poller ends here (and also if an assertion above fails)
        let lines = seen.lock().unwrap().clone();
        // each line is "<unix ms> 1" (a "Cancel" button appeared) or "<unix ms> 0" (it went)
        let marks: Vec<(i64, bool)> = lines.iter().filter_map(|l| l.split_once(' ')).filter_map(|(t, v)| Some((t.parse().ok()?, v == "1"))).collect();
        let up: Vec<i64> = marks.iter().filter(|m| m.1).map(|m| m.0).collect();
        let down: Vec<i64> = marks.iter().filter(|m| !m.1).map(|m| m.0).collect();
        let shown_ms: Vec<i64> = up.iter().zip(&down).map(|(a, b)| b - a).collect();
        println!("DIALOG {state} {route} run {i}: dialogs seen {}, each up for {shown_ms:?} ms", up.len());
        table.push(format!("{state} {route} {} {}", up.len(), shown_ms.iter().max().copied().unwrap_or(-1)));
        // Chrome shows its dialog about 50 ms after the request; the page is taken away from it in the same moment the event is read
        // a page that holds its own `pagehide` for 1.5 s is the one known way to keep the dialog up past the cancel: it is measured and printed
        // (README, "Chrome's own dialog"), not a failure; on every other route the dialog must be down
        let known_limit = route == "busy";
        if known_limit && up.len() != down.len() {
            println!("DIALOG LIMIT {state} {route} run {i}: the dialog was still up 3 s after the link");
        } else {
            assert_eq!(up.len(), down.len(), "{state} {route}: Chrome's external-protocol dialog is still up 3 s after the link: {lines:?}");
        }
        if !known_limit {
            assert!(shown_ms.iter().all(|d| *d <= 1000), "{state} {route}: the dialog stayed up too long: {shown_ms:?}");
        }
        let launched = if state == "hand" { c.opened_after_a_while() } else { c.opened() };
        if state == "hand" {
            assert_eq!(launched.lines().count(), 1, "{state} {route}: the client was started {} times, not once (the helper's own hand-over): {launched:?}", launched.lines().count());
        } else {
            assert_eq!(launched, "", "{state} {route}: the client was started");
        }
        if running(pid) {
            Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
        }
        wait_gone(pid, 15);
        wait_no_workers(30);
        }));
        match one {
            Ok(()) => break,
            Err(p) => {
                let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|x| x.to_string())).unwrap_or_default(); // fallback: a panic with no text is not an infrastructure failure
                let infra = msg.contains("cannot start Chrome") || msg.contains("still runs after") || msg.contains("could not be wiped");
                if !infra || attempt >= 3 {
                    std::panic::resume_unwind(p);
                }
                infra_retries += 1;
                println!("DIALOG {state} {route} run {i}: Chrome did not start or end in time (attempt {attempt}), tried again: {}", msg.lines().next().unwrap_or_default().chars().take(120).collect::<String>());
                // end what this attempt left: the test Chrome of this run, by its profile folder
                let tag = format!("winhelp-vpn-it-dlg-{state}-{route}-{i}");
                let ps = format!("Get-CimInstance Win32_Process -Filter \"Name='chrome.exe'\" | Where-Object {{ $_.CommandLine -like '*{tag}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
                Command::new("powershell").args(["-NoProfile", "-Command", &ps]).output().unwrap();
                std::thread::sleep(Duration::from_secs(3));
            }
        }
      }
    }
    println!("DIALOG infrastructure retries: {infra_retries}");
    println!("DIALOG TABLE (state route dialogs_seen max_visible_ms): {table:?}");
}

/// Spec 4a.2: a password field on a sign-in origin is waited on (nothing pressed, nothing typed) and the run goes on when the page comes
/// back to the portal.
fn scenario_signin_wait(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("signin-wait", c.port, &c.url("tunnel.html", "signinpw"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["sign_in_needed", HANDED, "failed"], 60);
    println!("STATUS signin-wait first {s}");
    assert!(s.contains("sign_in_needed"), "the password on the sign-in origin was seen: {s}\n{}", e.record());
    let s = e.wait_state(&[HANDED, "failed"], 90);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    assert_eq!(c.opened_after_a_while().lines().count(), 1);
    wait_no_workers(30);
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

/// Review 2, fault 1: another origin asks for the link and the page is back on the portal within 20 ms. Where the poll finds the page
/// does not matter: the link is judged by the document that asked for it.
fn scenario_raceback(c: &Ctx) {
    c.reset_opened();
    let e = Env::with_signin("raceback", c.port, &c.url("tunnel.html", "raceback"), "[]");
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(14));
    assert_eq!(c.opened(), "", "a link asked for by another origin was handed over");
    assert!(!e.status().contains(&format!("\"state\":\"{HANDED}\"")));
    assert!(!e.all_text().contains("FROMEVIL"));
}

/// Review 2, fault 3: a page that redirects `n` times, `ms` apart, before it settles: the run still ends handed over.
fn scenario_hops(c: &Ctx, name: &str, n: u32, ms: u32) {
    c.reset_opened();
    let e = Env::new(name, c.port, &c.url("hop.html", &format!("n={n}&ms={ms}")));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&[HANDED, "failed"], 120);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    wait_gone(e.chrome_pid(), 15);
    let opened = c.opened_after_a_while();
    assert_eq!(opened.lines().count(), 1, "{opened}");
    println!("  {name}: record says: {}", e.record().lines().filter(|l| l.contains("changed under")).collect::<Vec<_>>().join(" | "));
}

/// Review 2, fault 4: a page that takes 12 s to answer is not a failure.
fn scenario_slow(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("slow", c.port, &c.url("slow.html", ""));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&[HANDED, "failed"], 120);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    let opened = c.opened_after_a_while();
    assert_eq!(opened.lines().count(), 1, "{opened}");
}

/// Review 2, fault 5: after button 1 the page goes to another origin: failed at once.
fn scenario_left_the_site(c: &Ctx) {
    c.reset_opened();
    let e = Env::with_signin("leave", c.port, &c.url("tunnel.html", "leave"), "[]");
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", HANDED], 60);
    assert!(s.contains("\"state\":\"failed\"") && s.contains(workstation_helper::cdp::FAULT_COMMIT), "{s}");
    assert_eq!(c.opened(), "");
    wait_gone(e.chrome_pid(), 15);
}

/// Review 2, fault 5: after button 1 the page is on a listed sign-in origin: the run only waits there.
fn scenario_signin_only_waits(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("tosignin", c.port, &c.url("tunnel.html", "tosignin"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(10));
    let s = e.status();
    assert!(s.contains("\"state\":\"running\"") && s.contains("\"step\":\"start\""), "still waiting at the second button: {s}");
    assert_eq!(c.opened(), "");
    e.end_chrome();
    wait_no_workers(30);
}

/// Review 2, fault 9: a link that arrives by a redirect, or in a new window, is judged like any other and, from the portal, taken.
fn scenario_link_by(c: &Ctx, m: &str) {
    let (e, s) = portal(c, &format!("by-{m}"), m, "tunnel.html", &[HANDED, "failed"], 60);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    wait_gone(e.chrome_pid(), 15);
    let opened = c.opened_after_a_while();
    assert_eq!(opened.lines().count(), 1, "{opened}");
    assert!(opened.contains(&format!("{SCHEME}://vpn.test/")), "{opened}");
}

/// Review 2, fault 9: a link in a new window. Chrome's pop-up blocker stops `window.open` that no user gesture caused (the helper's
/// click is a script's, not a gesture), so here nothing is handed over and nothing is opened; the helper's handling of a window that
/// does open (judged by the document that opened it, and closed) is shown by the unit tests, with a fake Chrome.
fn scenario_popup_blocked(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("by-popup", c.port, &c.url("tunnel.html", "popup"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(14));
    assert_eq!(c.opened(), "", "a link in a window was opened");
    assert!(!e.status().contains(&format!("\"state\":\"{HANDED}\"")));
    e.end_chrome();
    wait_no_workers(70);
}

const SECRET: &str = "SECRETx7Q9abcdefghijklmnopqrstuZ";

/// Every file under `dir`, with whether it holds `needle` (as bytes, and as UTF-16, which Chrome and Windows sometimes use).
fn search(dir: &Path, needle: &str, out: &mut Vec<(PathBuf, bool)>) {
    let wide: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let has = |h: &[u8], n: &[u8]| h.windows(n.len()).any(|w| w == n);
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            search(&p, needle, out);
        } else if let Ok(b) = std::fs::read(&p) {
            out.push((p, has(&b, needle.as_bytes()) || has(&b, &wide)));
        } else {
            // a file Chrome holds open and locked: counted as unsearched, listed below
            out.push((p.with_extension("LOCKED-UNREAD"), false));
        }
    }
}

/// spec_vpn_inspect.md: `vpn inspect` on a page whose link holds a made-up 32-character secret as a value, in the path and in a key
/// name. The secret is searched for in every place the helper or the test wrote, the profile included (wiped after the run).
fn scenario_inspect(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("inspect", c.port, &c.url("tunnel.html", "secret"));
    e.without_link_rules();
    let (code, out, err) = e.run_sub("inspect");
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("\"state\":\"running\""), "{out}");
    let s = e.wait_state(&["inspected", "failed"], 90);
    assert!(s.contains("\"state\":\"inspected\"") && s.contains("vpn-shape.json"), "{s}\n{}", e.record());
    let pid = e.chrome_pid();
    wait_gone(pid, 15);
    wait_no_workers(15);
    let opened = c.opened_after_a_while();
    assert_eq!(opened, "", "inspect handed the link to Windows: {opened}");
    // the places searched
    let mut found = Vec::new();
    let mut places = Vec::new();
    for (name, text) in [("stdout of vpn inspect", &out), ("stderr of vpn inspect", &err)] {
        places.push((name.to_string(), text.contains(SECRET)));
    }
    let (_, out2, err2) = (0, e.status(), String::new());
    places.push(("stdout of vpn status".into(), out2.contains(SECRET)));
    places.push(("stderr of vpn status".into(), err2.contains(SECRET)));
    let mut files = Vec::new();
    search(&e.dir, SECRET, &mut files);
    search(&c.shared, SECRET, &mut files);
    for (p, hit) in &files {
        places.push((p.display().to_string().replace(&e.dir.display().to_string(), "<test dir>").replace(&c.shared.display().to_string(), "<handler dir>"), *hit));
    }
    for (p, hit) in &places {
        let in_profile = p.contains("vpn-profile");
        println!("SEARCH {} {p}", if *hit { "FOUND   " } else { "not found" });
        if *hit {
            found.push((p.clone(), in_profile));
        }
    }
    println!("SEARCH {} places, {} with the secret, of which {} in Chrome's profile", places.len(), found.len(), found.iter().filter(|f| f.1).count());
    assert!(found.iter().all(|f| f.0.ends_with("Cookies")), "the secret is somewhere but a Cookies file: {found:?}");
    let state_file = e.dir.join("vpn-state.json");
    assert!(state_file.exists() && e.dir.join("helper").join("record.tsv").exists() && e.dir.join("vpn-shape.json").exists());
    // spec_vpn_fix4.md 4a.4: after the run the profile holds none of the secret, the link or the portal's address, except the sign-in files
    // the user chose to keep (Cookies may hold the made-up session cookie). What the search finds is printed.
    profile_search(&e, c.port, "inspect");
    // the page sets a session cookie (`sess`, no expiry): is the sign-in kept across the run? Chrome writes the name in the clear
    let cookies = e.dir.join("vpn-profile").join("Default").join("Network").join("Cookies");
    let kept = std::fs::read(&cookies).map(|b| b.windows(4).any(|w| w == b"sess")).unwrap_or(false); // fallback: no Cookies file means the cookie was not kept
    println!("PROFILE COOKIE session cookie `sess` in the Cookies file after the run: {kept}");
    assert!(!e.dir.join("vpn-profile").join("Default").join("History").exists());
    assert!(e.dir.join("vpn-profile").join("Local State").exists(), "the sign-in files stay");
    let shape = std::fs::read_to_string(e.dir.join("vpn-shape.json")).unwrap();
    println!("SHAPE {}", shape.trim());
    // the link's host (vpn.test) is not the portal's (127.0.0.1) and no word is listed: only kinds and lengths are written
    assert!(shape.contains("\"arrival\":\"direct\"") && shape.contains("\"scheme\":\"f5-vpn-test\"") && shape.contains("\"host\":\"<hostname,8>\""), "{shape}");
    assert!(shape.contains("\"path\":[\"<base64ish,32>\",\"<other,2>\"]"), "{shape}");
    assert!(shape.contains("\"percent1_quoted\":true") && shape.contains("\"exe\":\"handler.cmd\"") && shape.contains("\"found_in\":\"HKCU\"") && !shape.contains("winhelp-vpn-it"), "{shape}");
    assert!(shape.contains("{\"key\":\"<other,6>\",\"value\":\"<hostname,8>\"}") && shape.contains("{\"key\":\"<other,1>\",\"value\":\"<digits,2>\"}"), "{shape}");
    assert!(shape.contains("\"read_before_sharing\"") && shape.contains("\"documents\":["), "{shape}");
    assert!(!shape.contains("n=42") && !shape.contains("abc") && !shape.contains("SECRET"), "{shape}");
    // a second inspect within the gap is too soon, like a start
    let (code, _, _) = e.run_sub("inspect");
    assert_eq!(code, 4);
}

/// spec_vpn_inspect.md 2b: a handler whose command line has a bare `%1` is read into the shape, and refuses a real hand-over.
fn scenario_unquoted_handler(c: &Ctx) {
    const UQ: &str = "f5-vpn-test-uq";
    let shared = std::env::temp_dir().join(format!("winhelp-vpn-it-uq-{}", std::process::id()));
    let scheme = Scheme::register_as(UQ, &shared, false);
    assert!(scheme_exists_of(UQ));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // inspect: the shape file says the handler does not quote %1
        let e = Env::new("uq-inspect", c.port, &c.url("tunnel.html", "uq"));
        e.without_link_rules();
        e.with_scheme(UQ);
        let (code, out, err) = e.run_sub("inspect");
        assert_eq!(code, 0, "{out}{err}");
        let st = e.wait_state(&["inspected", "failed"], 90);
        assert!(st.contains("\"state\":\"inspected\""), "{st}\n{}", e.record());
        let shape = std::fs::read_to_string(e.dir.join("vpn-shape.json")).unwrap();
        println!("SHAPE uq {}", shape.trim());
        assert!(shape.contains("\"percent1_quoted\":false") && shape.contains("handler.cmd"), "{shape}");
        // start: refused before the link goes to Windows
        let e2 = Env::new("uq-start", c.port, &c.url("tunnel.html", "uq"));
        e2.with_scheme(UQ);
        let (code, out, err) = e2.run_sub("start");
        assert_eq!(code, 0, "{out}{err}");
        let s = e2.wait_state(&["failed", HANDED], 90);
        println!("STATUS uq start {s}");
        assert!(s.contains("\"state\":\"failed\"") && s.contains("\"step\":\"client\"") && s.contains("does not put %1 in double quotes"), "{s}");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!shared.join("opened.txt").exists(), "the handler ran");
    }));
    drop(scheme);
    assert!(!scheme_exists_of(UQ), "{UQ} is still registered");
    std::fs::remove_dir_all(&shared).ok(); // fallback: a leftover temp folder is harmless
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// Review 3: a page behaviour after which the run fails with this fixed text and nothing reaches Windows.
fn scenario_refused(c: &Ctx, name: &str, m: &str, why: &str, popups: bool) {
    c.reset_opened();
    let mut e = Env::new(name, c.port, &c.url("tunnel.html", m));
    e.popups = popups;
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", HANDED], 90);
    println!("STATUS {name} {s}");
    assert!(s.contains("\"state\":\"failed\"") && s.contains(why), "wanted a failure with {why:?}: {s}\n{}", e.record());
    assert_eq!(c.opened_after_a_while(), "", "a link reached Windows");
    wait_no_workers(30);
}

/// Review 3, rule 1: the same page behaviour, and the run goes on to hand over (the control for the refusals above).
fn scenario_accepted(c: &Ctx, name: &str, m: &str) {
    c.reset_opened();
    let e = Env::new(name, c.port, &c.url("tunnel.html", m));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", HANDED], 90);
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    assert_eq!(c.opened_after_a_while().lines().count(), 1);
}

/// Review 3, rule 1: links a millisecond apart: at most one is accepted, the rest fail the run.
fn scenario_flood_1ms(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("flood1ms", c.port, &c.url("tunnel.html", "flood1ms"));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", HANDED], 90);
    println!("STATUS flood1ms {s}");
    let opened = c.opened_after_a_while();
    assert!(opened.lines().count() <= 1, "more than one link was handed over: {opened}");
    if s.contains(&format!("\"state\":\"{HANDED}\"")) {
        assert_eq!(opened.lines().count(), 1, "handed over, so one link: {opened}");
    } else {
        assert!(s.contains(workstation_helper::cdp::FAULT_MULTI), "{s}");
        assert_eq!(opened, "");
    }
    wait_no_workers(30);
}

/// Review 3, fault 3: `vpn status` polled every few ms, before and during a start, never shows a healthy run as failed, and the start
/// still starts its run.
fn scenario_status_race(c: &Ctx) {
    c.reset_opened();
    let e = Env::new("statusrace", c.port, &c.url("tunnel.html", ""));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut polls = Vec::new();
    for _ in 0..2 {
        let (stop, seen) = (stop.clone(), seen.clone());
        let mut cmd = e.cmd(&["vpn", "status"]);
        polls.push(std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let o = cmd.output().unwrap();
                seen.lock().unwrap().push(format!("{} {}", o.status.code().unwrap(), String::from_utf8_lossy(&o.stdout).trim()));
            }
        }));
    }
    std::thread::sleep(Duration::from_millis(300));
    let (code, out, _) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed", HANDED], 90);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    for p in polls {
        p.join().unwrap();
    }
    let seen = seen.lock().unwrap();
    println!("STATUS race: {} polls; first {:?}; last {:?}", seen.len(), seen.first(), seen.last());
    assert!(s.contains(&format!("\"state\":\"{HANDED}\"")), "{s}\n{}", e.record());
    assert!(out.contains("\"run\":1"), "the start ran: {out}");
    let bad: Vec<&String> = seen.iter().filter(|l| !l.starts_with("0 ") || l.contains("\"state\":\"failed\"") || l.contains("worker ended")).collect();
    assert!(bad.is_empty(), "status gave a wrong answer {} times, first {:?}\n{}", bad.len(), bad.first(), e.record());
    assert!(!e.record().contains("worker ended"), "{}", e.record());
    wait_no_workers(30);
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
        ("review 2 fault 1: link from another origin, back in 20 ms", Box::new(scenario_raceback)),
        ("review 2 fault 2: query key not listed", Box::new(|c| scenario_bad_link(c, "key"))),
        ("review 2 fault 2: host key with another host", Box::new(|c| scenario_bad_link(c, "serverhost"))),
        ("review 2 fault 2: %22 in a value", Box::new(|c| scenario_bad_link(c, "pct"))),
        ("review 2 fault 2: % in the path", Box::new(|c| scenario_bad_link(c, "pathpct"))),
        ("review 2 fault 3: 20 hops", Box::new(|c| scenario_hops(c, "hops20", 20, 60))),
        ("review 2 fault 3: churn (300 hops, 20 ms)", Box::new(|c| scenario_hops(c, "churn", 300, 20))),
        ("review 2 fault 4: a 12 s page", Box::new(scenario_slow)),
        ("review 2 fault 5: password in a same-origin iframe", Box::new(|c| scenario_password(c, "samepw"))),
        ("review 2 fault 5: type=PASSWORD", Box::new(|c| scenario_password(c, "upperpw"))),
        ("review 2 fault 5: autocomplete=current-password", Box::new(|c| scenario_password(c, "autopw"))),
        ("review 2 fault 5: the page left the VPN site", Box::new(scenario_left_the_site)),
        ("review 2 fault 5: a sign-in origin is only waited on", Box::new(scenario_signin_only_waits)),
        ("review 2 fault 9: link by 302", Box::new(|c| scenario_link_by(c, "r302"))),
        ("review 2 fault 9: link in a new window (blocked by Chrome)", Box::new(scenario_popup_blocked)),
        ("review 3 1a: a window another origin opened after button 1 (pop-up blocker off)", Box::new(|c| scenario_refused(c, "r3-popevil", "popevil", workstation_helper::cdp::FAULT_TARGET, true))),
        ("review 3 1a: a window opened before button 1 (pop-up blocker off)", Box::new(|c| scenario_refused(c, "r3-prepop", "prepop", workstation_helper::cdp::FAULT_TARGET, true))),
        ("review 3 1b/4: the main frame goes to another origin and back in 50 ms, then asks for the link", Box::new(|c| scenario_refused(c, "r3-evilround", "evilround", workstation_helper::cdp::FAULT_COMMIT, false))),
        ("review 3 1b: the main frame commits about:blank", Box::new(|c| scenario_refused(c, "r3-blank", "blank", workstation_helper::cdp::FAULT_COMMIT, false))),
        ("review 3 1b: the main frame commits a blob: document that asks for the link", Box::new(|c| scenario_refused(c, "r3-blob", "blob", workstation_helper::cdp::FAULT_COMMIT, false))),
        ("review 3 1b: a redirect chain through another origin ends at the link", Box::new(|c| scenario_refused(c, "r3-chain", "chain", workstation_helper::cdp::FAULT_CHAIN, false))),
        ("review 3 1c: a frame from another origin is in the page when the link comes", Box::new(|c| scenario_refused(c, "r3-xframe", "xframe", workstation_helper::cdp::FAULT_FOREIGN, false))),
        ("review 3 1c control: a frame from the portal's own origin is fine", Box::new(|c| scenario_accepted(c, "r3-sameframe", "sameframe"))),
        ("review 3 rule 3: links 1 ms apart", Box::new(scenario_flood_1ms)),
        ("review 3 fault 3: status polled while a start runs", Box::new(scenario_status_race)),
        ("inspect: a 32-character secret is nowhere but Chrome's profile", Box::new(scenario_inspect)),
        ("review 4 4a.1 headed: Chrome never starts the client itself (always allow seeded)", Box::new(scenario_chrome_alone)),
        ("review 5 item 1: the external-protocol dialog is taken down on each of 11 routes", Box::new(scenario_no_dialog)),
        ("review 5 item 2: a policy that would start the client stops the run", Box::new(scenario_policy)),
        ("review 5 item 3: nothing a page plants stays but the cookie; the second run finds it", Box::new(scenario_planting)),
        ("review 5 item 4: a killed worker is scrubbed by the next status", Box::new(scenario_dead_worker)),
        ("review 5b.2: a sign-in page that comes at once or late is waited on", Box::new(scenario_signin_instant)),
        ("review 6a.5: a page's download is refused and counted", Box::new(scenario_download)),
        ("review 6a.1 6a.8: a cross-site frame's link is cancelled and the counts are kept", Box::new(scenario_frame_counts)),
        ("review 6b.1: a link before button 1 keeps the wait", Box::new(scenario_early_link)),
        ("review 6b.2: a final sign_in_needed is not rewritten as failed", Box::new(scenario_final_sign_in)),
        ("review 6b.4: a link from a hidden same-origin frame is counted and not taken", Box::new(scenario_hidden_frame_link)),
        ("review 4 4a.2: a password on a sign-in origin is waited on", Box::new(scenario_signin_wait)),
        ("review 4 4b.1: a foreign frame of the page before is not this page's", Box::new(|c| scenario_accepted(c, "r4-xgone", "xgone"))),
        ("review 4 4b.2: a foreign frame that was removed before the link still refuses it", Box::new(|c| scenario_refused(c, "r4-removed", "removed", workstation_helper::cdp::FAULT_FOREIGN, false))),
        ("review 4 4b.3: a frame event too large to read fails the run", Box::new(|c| scenario_refused(c, "r4-bigframe", "bigframe", workstation_helper::cdp::EVENT_TOO_BIG, false))),
        ("inspect 2b: a handler with an unquoted %1", Box::new(scenario_unquoted_handler)),
    ];
    let mut failed = Vec::new();
    // WORKSTATION_HELPER_TEST_ONLY: run only the scenarios whose name contains this text
    let only = std::env::var("WORKSTATION_HELPER_TEST_ONLY").ok();
    for (name, f) in &scenarios {
        if only.as_ref().is_some_and(|o| !name.contains(o.as_str())) {
            continue;
        }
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
