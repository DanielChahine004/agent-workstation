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

fn answer(mut s: TcpStream, port: u16) {
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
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
        Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len()),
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
        Env { dir, mutex: format!(r"Local\AgentWorkstationVpnIt{name}{}", std::process::id()), popups: false }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("WORKSTATION_HELPER_VPN_DIR", &self.dir).env("WORKSTATION_HELPER_VPN_MUTEX", &self.mutex);
        if self.popups {
            c.env("WORKSTATION_HELPER_TEST_ALLOW_POPUPS", "1");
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
    assert!(s.contains("sign in at the PC: the VPN page asked for a password"), "{s}");
    let pid = e.chrome_pid();
    std::thread::sleep(Duration::from_secs(2));
    assert!(running(pid), "Chrome was left open for the user");
    // end the Chrome this test started, by its process id; the worker then ends too
    Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).output().unwrap();
    wait_gone(pid, 15);
    wait_no_workers(20);
}

/// Searches the profile for each needle; what is found is printed, and only the Cookies file may hold any (the user's choice).
fn profile_search(e: &Env, port: u16, label: &str) {
    let portal = format!("127.0.0.1:{port}");
    for needle in [SECRET, "f5-vpn-test://", portal.as_str()] {
        let mut hits = Vec::new();
        search(&e.dir.join("vpn-profile"), needle, &mut hits);
        let names: Vec<String> = hits.iter().filter(|h| h.1).map(|h| h.0.strip_prefix(&e.dir).unwrap().display().to_string()).collect();
        println!("PROFILE SEARCH {label} {needle:?}: {} files searched, found in {names:?}", hits.len());
        assert!(names.iter().all(|n| n.ends_with("Cookies")), "{needle:?} is in the profile after {label}: {names:?}");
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
