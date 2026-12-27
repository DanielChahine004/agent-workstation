//! Drives real Chrome (headless, as the helper runs it) through `workstation-helper vpn` against local stand-in pages (tests/vpn_pages/,
//! served from 127.0.0.1 and 127.0.0.2 by this test), with a stand-in link scheme (`f5-vpn-test`, registered for this test only under
//! HKCU, removed after and checked gone) whose handler starts a stand-in client program (a copy of `ping.exe` under another name, in this
//! test's own folder). Nothing real is opened or started. Windows only, `--ignored`, built with the test switch for http pages:
//! `cargo test --features test-pages --test vpn_chrome -- --ignored --nocapture --test-threads=1`. It needs Chrome
//! (`WORKSTATION_HELPER_TEST_CHROME`, else the usual install path) and takes a few minutes.
//!
//! Scenarios (each prints `SCENARIO name: result`): a whole run to `connected_client_started`; a password page answered through
//! `vpn view` (a tap on the field, the text, Enter, the run goes on) followed by the search of the disk for what was typed and for a frame;
//! a portal page on another origin (nothing is clicked); a launch from a frame on another origin (`chrome_asked`).
//! Everything is in a temp folder passed by `WORKSTATION_HELPER_VPN_DIR`; the real `%LOCALAPPDATA%\agent-workstation` is not touched.
#![cfg(all(windows, feature = "test-pages"))]

use std::io::{BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant, SystemTime};

const EXE: &str = env!("CARGO_BIN_EXE_workstation-helper");
const SCHEME: &str = "f5-vpn-test";
const CLIENT: &str = "winhelp-standin.exe";
const TOKEN: &str = "00112233445566778899aabbccddeeff";

fn chrome() -> PathBuf {
    let p = PathBuf::from(std::env::var("WORKSTATION_HELPER_TEST_CHROME").unwrap_or_else(|_| r"C:\Program Files\Google\Chrome\Application\chrome.exe".into())); // fallback: the usual install path; the variable names another
    assert!(p.exists(), "Chrome not found at {}; set WORKSTATION_HELPER_TEST_CHROME", p.display());
    p
}

fn pages() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("vpn_pages")
}

/// Serves tests/vpn_pages on 127.0.0.1 (`{{PORT}}` in a page is its own port); 127.0.0.2 is another origin. Returns the port.
fn serve() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let l2 = TcpListener::bind(("127.0.0.2", port)).unwrap();
    for l in [l, l2] {
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || answer(s));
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

fn answer(mut s: TcpStream) {
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    if let Some(q) = target.strip_prefix("/report.html?") {
        REPORTS.lock().unwrap().push(q.to_string());
    }
    let path = target.split('?').next().unwrap().trim_start_matches('/').to_string();
    let ok = !path.is_empty() && path.bytes().all(|b| b.is_ascii_lowercase() || b == b'.');
    let body = if ok { std::fs::read_to_string(pages().join(&path)).ok() } else { None };
    let reply = match body {
        Some(b) => format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len()),
        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
    };
    s.write_all(reply.as_bytes()).ok(); // fallback: a page whose reader went away needs no answer
}

struct Env {
    dir: PathBuf,
    mutex: String,
    started: SystemTime,
}

impl Env {
    /// `portal_url` is the page the run opens; the portal's origin is 127.0.0.1's, the sign-in origin is localhost's.
    fn new(name: &str, port: u16, portal_url: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("winhelp-vpn-it-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            "chrome = '{}'\nportal_url = '{portal_url}'\nbutton1 = 'Student VPN Tunnel'\nbutton2 = 'Start'\nscheme = '{SCHEME}'\nclient_exe = '{CLIENT}'\nportal_origin = 'http://127.0.0.1:{port}'\nsignin_origins = ['http://localhost:{port}']\n",
            chrome().display()
        );
        std::fs::write(dir.join("vpn.toml"), toml).unwrap();
        Env { dir, mutex: format!(r"Local\AgentWorkstationVpnIt{name}{}", std::process::id()), started: SystemTime::now() }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args).env("WORKSTATION_HELPER_VPN_DIR", &self.dir).env("WORKSTATION_HELPER_VPN_MUTEX", &self.mutex);
        c
    }

    fn start(&self) -> (i32, String) {
        std::fs::write(self.dir.join("vpn-token"), TOKEN).unwrap();
        // `output` returns only when every copy of the pipe's write end is closed: a worker that inherited it would hold this up
        let o = self.cmd(&["vpn", "start", "--token", TOKEN]).output().unwrap();
        assert!(!String::from_utf8_lossy(&o.stdout).contains(TOKEN) && !String::from_utf8_lossy(&o.stderr).contains(TOKEN));
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap())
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

    /// Ends the Chrome processes this test started (found by this test's own folder in their command line), by process id.
    fn end_chrome(&self) {
        let name = self.dir.file_name().unwrap().to_str().unwrap();
        let q = format!("Get-CimInstance Win32_Process -Filter \"Name='chrome.exe'\" | Where-Object {{ $_.CommandLine -like '*{name}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
        Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    }

    /// `vpn view --token`, with its standard input and output piped; the view's own token file is written first.
    fn view(&self) -> View {
        std::fs::write(self.dir.join("vpn-view-token"), TOKEN).unwrap();
        let mut child = self.cmd(&["vpn", "view", "--token", TOKEN]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take().unwrap();
        View { child, rx, stdin }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.end_chrome();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::remove_dir_all(&self.dir).ok(); // fallback: a leftover temp folder is harmless
    }
}

struct View {
    child: Child,
    rx: Receiver<String>,
    stdin: ChildStdin,
}

impl View {
    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// The next line within `secs`, if any.
    fn next(&self, secs: u64) -> Option<String> {
        self.rx.recv_timeout(Duration::from_secs(secs)).ok()
    }

    /// The first picture line.
    fn first_frame(&self) -> String {
        loop {
            let l = self.next(30).expect("no picture within 30 s");
            if l.starts_with("{\"frame\"") {
                return l;
            }
        }
    }

    /// Lines up to and including the final `closed` line; returns the reason (and keeps one picture for the disk search).
    fn until_closed(&mut self, secs: u64, keep: &mut Option<String>) -> String {
        let t = Instant::now();
        loop {
            let Some(l) = self.next(secs) else {
                let status = self.child.try_wait().ok().flatten().map(|s| s.to_string());
                let mut err = String::new();
                if let Some(mut e) = self.child.stderr.take() {
                    e.read_to_string(&mut err).ok(); // fallback: an unreadable stderr is shown empty, in this failure message only
                }
                panic!("no closed line within {secs} s (viewer exit {status:?}, stderr: {err})");
            };
            if let Some(r) = l.strip_prefix("{\"closed\":\"") {
                return r.trim_end_matches("\"}").to_string();
            }
            if l.starts_with("{\"frame\"") {
                *keep = Some(l);
            } else {
                println!("view line: {l}");
            }
            assert!(t.elapsed() < Duration::from_secs(secs), "no closed line within {secs} s");
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.child.kill().ok(); // fallback: a viewer that already ended needs no kill
        self.child.wait().ok(); // fallback: as above
    }
}

fn b64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => 255,
    };
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        acc = (acc << 6) | u32::from(val(c));
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// Width and height from a JPEG's start-of-frame marker.
fn jpeg_size(b: &[u8]) -> (u32, u32) {
    assert!(b.starts_with(&[0xFF, 0xD8]), "not a JPEG");
    let mut i = 2;
    while i + 9 < b.len() {
        assert_eq!(b[i], 0xFF);
        let m = b[i + 1];
        if (0xC0..=0xCF).contains(&m) && ![0xC4, 0xC8, 0xCC].contains(&m) {
            return (u32::from(b[i + 7]) << 8 | u32::from(b[i + 8]), u32::from(b[i + 5]) << 8 | u32::from(b[i + 6]));
        }
        i += 2 + (usize::from(b[i + 2]) << 8 | usize::from(b[i + 3]));
    }
    panic!("no start-of-frame marker");
}

fn field(line: &str, key: &str) -> u32 {
    let k = format!("\"{key}\":");
    let i = line.find(&k).unwrap() + k.len();
    line[i..].split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap()
}

fn report_value(key: &str) -> Option<String> {
    reports().iter().rev().find_map(|r| r.split('&').find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(str::to_string)))
}

/// Registers the stand-in scheme for this user; its handler logs the link and starts the stand-in client. Removed on drop.
struct Scheme {
    key: String,
    dir: PathBuf,
}

impl Scheme {
    fn register(dir: &Path) -> Scheme {
        let key = format!(r"HKCU\Software\Classes\{SCHEME}");
        assert!(!Command::new("reg").args(["query", &key]).output().unwrap().status.success(), "{key} is already registered: not this test's");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::copy(r"C:\Windows\System32\PING.EXE", dir.join(CLIENT)).unwrap();
        let handler = dir.join("handler.cmd");
        std::fs::write(&handler, format!("@echo \"%~1\">>\"%~dp0opened.txt\"\r\n@start \"\" /min \"%~dp0{CLIENT}\" -n 120 127.0.0.1 >nul\r\n")).unwrap();
        let reg = |args: &[&str]| {
            let o = Command::new("reg").arg("add").args(args).arg("/f").output().unwrap();
            assert!(o.status.success(), "reg add {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        reg(&[&key, "/ve", "/d", &format!("URL:{SCHEME}")]);
        reg(&[&key, "/v", "URL Protocol", "/d", ""]);
        reg(&[&format!(r"{key}\shell\open\command"), "/ve", "/d", &format!("\"{}\" \"%1\"", handler.display())]);
        Scheme { key, dir: dir.to_path_buf() }
    }

    fn opened(&self) -> String {
        std::fs::read_to_string(self.dir.join("opened.txt")).unwrap_or_default() // fallback: nothing was opened if there is no log
    }

    fn reset(&self) {
        std::fs::remove_file(self.dir.join("opened.txt")).ok(); // fallback: no log yet is the same as an empty one
    }

    /// Stand-in clients running from this test's own folder (by their path).
    fn clients(&self) -> usize {
        let q = format!("(Get-Process -Name winhelp-standin -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like '{}*' }} | Measure-Object).Count", self.dir.display());
        let o = Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0) // fallback: no number means none counted
    }

    fn end_clients(&self) {
        let q = format!("Get-Process -Name winhelp-standin -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like '{}*' }} | Stop-Process -Force", self.dir.display());
        Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    }
}

impl Drop for Scheme {
    fn drop(&mut self) {
        self.end_clients();
        let o = Command::new("reg").args(["delete", &self.key, "/f"]).output().unwrap();
        assert!(o.status.success() || std::thread::panicking(), "reg delete: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// How many `vpn run` workers of this test's own exe are running.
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

/// Files under `root` changed since `since`, up to a limit, searched for each needle as bytes and as UTF-16LE. Returns the hits.
fn search(root: &Path, since: SystemTime, needles: &[&str], hits: &mut Vec<String>, seen: &mut u32) {
    let Ok(rd) = std::fs::read_dir(root) else { return }; // fallback: a folder that cannot be listed (another user's) holds none of ours
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = e.metadata() else { continue }; // fallback: a file that vanished meanwhile is no hit
        if m.is_dir() {
            search(&p, since, needles, hits, seen);
        } else if *seen < 40_000 && m.len() < 64 << 20 && m.modified().is_ok_and(|t| t >= since) {
            *seen += 1;
            let Ok(b) = std::fs::read(&p) else { continue }; // fallback: a file another program holds open is skipped
            for n in needles {
                let utf16: Vec<u8> = n.encode_utf16().flat_map(u16::to_le_bytes).collect();
                for (label, nb) in [("bytes", n.as_bytes().to_vec()), ("utf16", utf16)] {
                    if b.windows(nb.len()).any(|w| w == nb.as_slice()) {
                        hits.push(format!("{} ({label}) in {}", n.chars().take(8).collect::<String>(), p.display()));
                    }
                }
            }
        }
    }
}

fn scenario_full(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::new("full", port, &format!("http://127.0.0.1:{port}/tunnel.html?plain"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["connected_client_started"], 120);
    assert!(s.contains("\"live\":false") && s.contains("\"error\":null"), "{s}");
    let r = reports();
    assert!(r.iter().any(|x| x.starts_with("clicked1")) && r.iter().any(|x| x.starts_with("clicked2")), "{r:?}");
    assert!(sc.opened().contains(&format!("{SCHEME}://vpn.test/?from=portal")), "the handler ran: {:?}", sc.opened());
    assert!(e.record().contains("phone alert count 1"), "{}", e.record());
    wait_no_workers(60);
    assert!(e.record().contains("VPN Chrome started"));
    println!("SCENARIO full: ok ({s})");
    sc.end_clients();
}

fn reports_clear() {
    REPORTS.lock().unwrap().clear();
}

fn scenario_password_view(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let marker = format!("PW-MARK-{}-zq81", std::process::id());
    let e = Env::new("pw", port, &format!("http://127.0.0.1:{port}/tunnel.html?pw"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["password_needed"], 90);
    assert!(s.contains("\"live\":true"), "{s}");
    // no token: refused, exit 3
    let o = e.cmd(&["vpn", "view", "--token", TOKEN]).output().unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", String::from_utf8_lossy(&o.stderr));
    let mut v = e.view();
    let frame = v.first_frame();
    let (w, h) = (field(&frame, "w"), field(&frame, "h"));
    let b = b64(frame.split("\"frame\":\"").nth(1).unwrap().split('"').next().unwrap());
    assert_eq!(jpeg_size(&b), (w, h), "the reported size is the picture's");
    assert!(w <= 780, "{w}");
    // a second viewer while the first is connected is refused (one pipe instance), and the first goes on
    std::fs::write(e.dir.join("vpn-view-token"), TOKEN).unwrap();
    let o = e.cmd(&["vpn", "view", "--token", TOKEN]).stdin(Stdio::null()).output().unwrap();
    assert!(!o.status.success(), "a second connection was accepted: {}", String::from_utf8_lossy(&o.stdout).chars().take(80).collect::<String>());
    std::fs::remove_file(e.dir.join("vpn-view-token")).ok(); // fallback: the first connection may have used it up already
    let vw: f64 = report_value("vw").expect("the page reported its width").parse().unwrap();
    let scale = f64::from(w) / vw;
    // the field is at css (10..310, 60..100): tap its middle
    v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (80.0 * scale) as i64));
    std::thread::sleep(Duration::from_millis(500));
    v.send(&format!("{{\"text\":\"{marker}\"}}"));
    std::thread::sleep(Duration::from_millis(500));
    v.send("{\"key\":\"Enter\"}");
    let mut kept = None;
    let reason = v.until_closed(60, &mut kept);
    assert_eq!(reason, "signed_in", "the view ends when the page is back on the portal with no password field");
    assert!(report_value("pw").as_deref() == Some("ok"), "the tap reached the field and the text went in: {:?}", reports());
    let s = e.wait_state(&["connected_client_started"], 120);
    assert!(sc.opened().contains("from=portal"));
    // a used token and a missing one are refused
    let o = e.cmd(&["vpn", "view", "--token", TOKEN]).output().unwrap();
    assert_eq!(o.status.code(), Some(3));
    wait_no_workers(60);
    // 5b.3: the typed text and a picture are nowhere on the disk (this test's folder, the temp folder, the profile folder)
    let frame_b64 = kept.unwrap_or(frame);
    let b64s = frame_b64.split("\"frame\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let mid = b64s.len() / 2;
    let slice = &b64s[mid..mid + 64];
    let mut hits = Vec::new();
    let mut seen = 0;
    // the search finds what it looks for: a control file with the marker, as bytes and as UTF-16LE, is found in both forms
    let control = e.dir.join("control.bin");
    let utf16: Vec<u8> = marker.encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(&control, [marker.as_bytes(), b"\n", &utf16].concat()).unwrap();
    search(&e.dir, e.started, &[&marker], &mut hits, &mut 0);
    assert_eq!(hits.len(), 2, "the control is found as bytes and as UTF-16: {hits:?}");
    std::fs::remove_file(&control).unwrap();
    hits.clear();
    search(&e.dir, e.started, &[&marker, slice], &mut hits, &mut seen);
    search(&std::env::temp_dir(), e.started, &[&marker, slice], &mut hits, &mut seen);
    println!("SCENARIO password_view: ok ({s}); disk search: {seen} files, {} hits", hits.len());
    assert!(hits.is_empty(), "{hits:?}");
    assert!(seen > 20, "the search saw only {seen} files");
    sc.end_clients();
}

fn scenario_other_origin(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::new("off", port, &format!("http://127.0.0.2:{port}/tunnel.html?off"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(20));
    let s = e.status();
    assert!(s.contains("\"state\":\"running\"") && s.contains("\"step\":\"portal\""), "{s}");
    assert!(report_value("loaded").is_some(), "the page was opened");
    let r = reports();
    assert!(!r.iter().any(|x| x.starts_with("clicked")), "nothing was clicked off the portal's origin: {r:?}");
    assert!(sc.opened().is_empty());
    println!("SCENARIO other_origin: ok ({s})");
}

fn scenario_frame_launch(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::new("frame", port, &format!("http://127.0.0.1:{port}/tunnel.html?frame"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["chrome_asked"], 120);
    assert!(s.contains("Chrome is asking to open the VPN client; open the live view to press Open, or use Chrome Remote Desktop"), "{s}");
    assert!(sc.opened().is_empty() && sc.clients() == 0, "a frame on another origin launched nothing: {:?}", sc.opened());
    // the view is accepted while Chrome's box is up, and a viewer can leave
    let mut v = e.view();
    let _ = v.first_frame();
    v.send("{\"close\":true}");
    let mut kept = None;
    assert_eq!(v.until_closed(20, &mut kept), "closed_by_user");
    println!("SCENARIO frame_launch: ok ({s})");
}

/// One scenario: its page server port and the stand-in scheme.
type Scenario = fn(u16, &Scheme);

#[test]
#[ignore = "drives real Chrome on this PC; run with --ignored and --features test-pages"]
fn real_chrome_headless_plain_flow() {
    let only = std::env::var("WORKSTATION_HELPER_TEST_ONLY").unwrap_or_default(); // fallback: no variable runs every scenario
    let port = serve();
    let key = format!(r"HKCU\Software\Classes\{SCHEME}");
    let sc = Scheme::register(&std::env::temp_dir().join(format!("winhelp-vpn-it-shared-{}", std::process::id())));
    let all: [(&str, Scenario); 4] = [("full", scenario_full), ("password", scenario_password_view), ("other", scenario_other_origin), ("frame", scenario_frame_launch)];
    for (name, f) in all {
        if only.is_empty() || only == name {
            f(port, &sc);
            wait_no_workers(120);
            sc.end_clients();
        }
    }
    drop(sc);
    assert!(!Command::new("reg").args(["query", &key]).output().unwrap().status.success(), "the stand-in scheme's key is gone");
    println!("SCENARIO cleanup: the HKCU key is gone");
}
