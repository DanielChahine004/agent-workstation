//! Drives real Chrome (headless, as the helper runs it) through `workstation-helper vpn` against local stand-in pages (tests/vpn_pages/,
//! served from 127.0.0.1 and 127.0.0.2 by this test), with a stand-in link scheme (`f5-vpn-test`, registered for this test only under
//! HKCU, removed after and checked gone) whose handler starts a stand-in client program (a copy of `ping.exe` under another name, in this
//! test's own folder). Nothing real is opened or started. Windows only, `--ignored`, built with the test switch for http pages:
//! `cargo test --features test-pages --test vpn_chrome -- --ignored --nocapture --test-threads=1`. It needs Chrome
//! (`WORKSTATION_HELPER_TEST_CHROME`, else the usual install path) and takes a few minutes.
//!
//! Scenarios (each prints `SCENARIO name: result`): a whole run to `connected_client_started`; a password page answered through
//! `vpn view` (a tap on the field, the text, Enter, the run goes on) followed by the search of the disk for what was typed and for a frame;
//! a portal page on another origin (nothing is clicked); a launch from a frame on another origin (`chrome_asked`, the run ends); `Default`
//! in the profile a junction to another profile (refused, untouched); the worker killed (Chrome gone within 2 s); a pipe made beforehand
//! and a channel file naming another process's pipe (no token sent); `mailto:` and `ms-settings:` links (nothing started).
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
        Env::with_buttons(name, port, portal_url, "button1 = 'Student VPN Tunnel'\nbutton2 = 'Start'\n")
    }

    /// As `new`, with no button names: manual mode, the user taps in the live view.
    fn manual(name: &str, port: u16, portal_url: &str) -> Env {
        Env::with_buttons(name, port, portal_url, "")
    }

    fn with_buttons(name: &str, port: u16, portal_url: &str, buttons: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("winhelp-vpn-it-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            "chrome = '{}'\nportal_url = '{portal_url}'\n{buttons}scheme = '{SCHEME}'\nclient_exe = '{CLIENT}'\nportal_origin = 'http://127.0.0.1:{port}'\nsignin_origins = ['http://localhost:{port}']\n",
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
        View { child, rx, stdin, dir: self.dir.clone() }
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
    /// The run's folder, for failure messages.
    dir: PathBuf,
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
            let record = std::fs::read_to_string(self.dir.join("helper").join("record.tsv")).unwrap_or_default(); // fallback: a missing record reads as empty, in this failure message only
            assert!(t.elapsed() < Duration::from_secs(secs), "no closed line within {secs} s; reports {:?}; record:\n{record}", reports());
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
/// A file that cannot be opened is not skipped: it is listed in `unreadable`, and the caller fails on any. (Exempt: an empty lock file, and
/// a file that was deleted between the listing and the open.)
fn search(root: &Path, since: SystemTime, needles: &[&str], hits: &mut Vec<String>, seen: &mut u32, unreadable: &mut Vec<String>) {
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) => {
            // a folder of this test's own that cannot be listed is a failure; other programs' folders in the temp folder are not ours
            if e.kind() != std::io::ErrorKind::NotFound && root.to_string_lossy().contains("winhelp-vpn-it") {
                unreadable.push(format!("folder {}: {e}", root.display()));
            }
            return;
        }
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = e.metadata() else { continue }; // fallback: a file that vanished between the listing and the question is no hit
        if m.is_dir() {
            search(&p, since, needles, hits, seen, unreadable);
        } else if *seen < 40_000 && m.len() < 64 << 20 && m.modified().is_ok_and(|t| t >= since) {
            *seen += 1;
            let b = match std::fs::read(&p) {
                Ok(b) => b,
                Err(err) => {
                    let ours = p.to_string_lossy().contains("winhelp-vpn-it");
                    // an empty lock file (Chrome's `lockfile`, a database's `LOCK`) is locked by its owner and has no content to hold anything;
                    // a file that was deleted between the listing and the open (Chrome's temporary files) is gone, not unreadable
                    let empty_lock = m.len() == 0 && p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("lockfile") || n.eq_ignore_ascii_case("LOCK"));
                    let gone = err.kind() == std::io::ErrorKind::NotFound;
                    if ours && !empty_lock && !gone {
                        unreadable.push(format!("{} ({err})", p.display()));
                    }
                    continue;
                }
            };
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
    // C1: the worker is gone; the client it started through Chrome is not, 10 s later, and nothing of the run's Chrome is
    let at = Instant::now();
    std::thread::sleep(Duration::from_secs(10));
    let (roots, others, _) = tree(&e);
    println!("C1: worker gone; {:?} later: {} stand-in client(s) alive, {} Chrome process(es), {} other(s)", at.elapsed(), sc.clients(), roots.len(), others.len());
    assert_eq!(sc.clients(), 1, "the client was killed with the worker's job");
    assert!(roots.is_empty(), "Chrome processes of the run are left: {roots:?}");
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
    let user_marker = format!("USER-MARK-{}-kd47", std::process::id());
    let code_marker = format!("CODE-MARK-{}-vh29", std::process::id());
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
    // the fields are at css x 10..310, y 10..50 (user name), 60..100 (code), 110..150 (password): tap the middle of each, then type
    for (y, text) in [(30.0, &user_marker), (80.0, &code_marker), (130.0, &marker)] {
        v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (y * scale) as i64));
        std::thread::sleep(Duration::from_millis(500));
        v.send(&format!("{{\"text\":\"{text}\"}}"));
        std::thread::sleep(Duration::from_millis(500));
    }
    v.send("{\"key\":\"Enter\"}");
    let mut kept = None;
    let reason = v.until_closed(60, &mut kept);
    assert_eq!(reason, "signed_in", "the view ends when the page is back on the portal with no password field");
    assert!(report_value("pw").as_deref() == Some("ok") && report_value("user").as_deref() == Some("ok") && report_value("code").as_deref() == Some("ok"), "the taps reached the fields and the texts went in: {:?}", reports());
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
    let mut unreadable = Vec::new();
    // the search finds what it looks for: a control file with the marker, as bytes and as UTF-16LE, is found in both forms
    let control = e.dir.join("control.bin");
    let utf16: Vec<u8> = marker.encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(&control, [marker.as_bytes(), b"\n", &utf16].concat()).unwrap();
    search(&e.dir, e.started, &[&marker], &mut hits, &mut 0, &mut Vec::new());
    assert_eq!(hits.len(), 2, "the control is found as bytes and as UTF-16: {hits:?}");
    std::fs::remove_file(&control).unwrap();
    hits.clear();
    let all = [marker.as_str(), user_marker.as_str(), code_marker.as_str(), slice];
    search(&e.dir, e.started, &all, &mut hits, &mut seen, &mut unreadable);
    search(&std::env::temp_dir(), e.started, &all, &mut hits, &mut seen, &mut unreadable);
    assert!(unreadable.is_empty(), "files that could not be opened: {unreadable:?}");
    println!("SCENARIO password_view: ok ({s}); disk search: {seen} files, {} hits", hits.len());
    assert!(hits.is_empty(), "{hits:?}");
    assert!(seen > 20, "the search saw only {seen} files");
    sc.end_clients();
}

/// Section 8: no button names. The portal shows, the state asks the user to tap, the view stays open, the user taps both buttons in the
/// view, and the client starts: connected_client_started, the view closed run_ended, the client alive after the worker.
fn scenario_manual(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::manual("manual", port, &format!("http://127.0.0.1:{port}/tunnel.html?manual"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["password_needed"], 90);
    assert!(s.contains("\"live\":true") && s.contains("\"step\":\"portal\"") && s.contains("tap the VPN buttons"), "{s}");
    let mut v = e.view();
    let frame = v.first_frame();
    let vw: f64 = report_value("vw").expect("the page reported its width").parse().unwrap();
    let scale = f64::from(field(&frame, "w")) / vw;
    // nothing was pressed by the helper: the page has seen no click before the user's tap
    assert!(!reports().iter().any(|x| x.starts_with("clicked")), "{:?}", reports());
    // the buttons are at css x 10..310, y 150..190 (tunnel) and 210..250 (start): the user taps the middle of each
    v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (170.0 * scale) as i64));
    let t = Instant::now();
    while !reports().iter().any(|x| x.starts_with("clicked1")) {
        assert!(t.elapsed() < Duration::from_secs(20), "the first tap did not click: {:?}", reports());
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(1500)); // the second button comes 800 ms after the first
    v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (230.0 * scale) as i64));
    let mut kept = None;
    let reason = v.until_closed(90, &mut kept);
    assert_eq!(reason, "run_ended", "the view stays open at the portal until the client starts");
    let s = e.wait_state(&["connected_client_started"], 120);
    assert!(s.contains("\"live\":false") && s.contains("\"error\":null"), "{s}");
    assert!(reports().iter().any(|x| x.starts_with("clicked2")), "{:?}", reports());
    assert!(sc.opened().contains(&format!("{SCHEME}://vpn.test/?from=portal")), "the handler ran: {:?}", sc.opened());
    wait_no_workers(60);
    std::thread::sleep(Duration::from_secs(5));
    let (roots, _, _) = tree(&e);
    println!("manual: {} stand-in client(s) alive after the worker, {} Chrome process(es)", sc.clients(), roots.len());
    assert_eq!(sc.clients(), 1, "the client did not outlive the worker");
    assert!(roots.is_empty(), "Chrome processes of the run are left: {roots:?}");
    println!("SCENARIO manual: ok ({s})");
    sc.end_clients();
}

/// R1: a portal that redirects to the sign-in page after 2 s never shows the tap text; the sign-in page's password text shows instead.
fn scenario_redirect(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::manual("redir", port, &format!("http://127.0.0.1:{port}/tunnel.html?redir"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let t = Instant::now();
    let mut n = 0;
    let mut last = String::new();
    while t.elapsed() < Duration::from_secs(9) {
        last = e.status();
        n += 1;
        assert!(!last.contains("tap the VPN buttons"), "the tap text came before the redirect: {last}");
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(reports().iter().any(|x| x.starts_with("loaded=pw")), "the sign-in page was reached: {:?}", reports());
    assert!(last.contains("\"state\":\"password_needed\"") && last.contains("a password is asked for"), "{last}");
    assert!(!e.record().contains("VPN portal shown"), "{}", e.record());
    println!("SCENARIO redirect: ok ({n} status reads in 9 s, none asked for taps; last: {last})");
}

/// Taps the middle of a stand-in button (css y given) in the view's picture.
fn tap_at(v: &mut View, scale: f64, y: f64) {
    v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (y * scale) as i64));
}

fn wait_record(e: &Env, needle: &str, secs: u64) {
    let t = Instant::now();
    while !e.record().contains(needle) {
        assert!(t.elapsed() < Duration::from_secs(secs), "the record has no {needle:?} within {secs} s; reports {:?}; record:\n{}", reports(), e.record());
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn wait_report(prefix: &str, secs: u64) {
    let t = Instant::now();
    while !reports().iter().any(|x| x.starts_with(prefix)) {
        assert!(t.elapsed() < Duration::from_secs(secs), "no report {prefix:?} within {secs} s: {:?}", reports());
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// R2: a link with target=_blank to the portal's origin: the new tab is shown in the view and takes the taps; its button press starts the client.
fn scenario_popup_allowed(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::manual("popok", port, &format!("http://127.0.0.1:{port}/tunnel.html?pop"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    e.wait_state(&["password_needed"], 90);
    let mut v = e.view();
    let frame = v.first_frame();
    let vw: f64 = report_value("vw").expect("the page reported its width").parse().unwrap();
    let scale = f64::from(field(&frame, "w")) / vw;
    tap_at(&mut v, scale, 170.0); // the link
    wait_record(&e, &format!("the view now shows http://127.0.0.1:{port}"), 30);
    wait_report("loaded=manual", 10);
    std::thread::sleep(Duration::from_millis(2000)); // the new tab's first picture
    tap_at(&mut v, scale, 170.0); // its first button
    wait_report("clicked1", 20);
    std::thread::sleep(Duration::from_millis(1500));
    tap_at(&mut v, scale, 230.0); // its second button
    let mut kept = None;
    let reason = v.until_closed(90, &mut kept);
    assert_eq!(reason, "run_ended");
    let s = e.wait_state(&["connected_client_started"], 120);
    assert!(sc.opened().contains(&format!("{SCHEME}://vpn.test/?from=portal")), "the handler ran: {:?}", sc.opened());
    wait_no_workers(60);
    println!("SCENARIO popup_allowed: ok (the new tab on the portal's origin was shown, took the taps and started the client: {s})");
    sc.end_clients();
}

/// R2: a link with target=_blank to another origin (127.0.0.2): the new tab is closed at once, the record says so, no input reaches it.
fn scenario_popup_blocked(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
        let e = Env::manual("popoff", port, &format!("http://127.0.0.1:{port}/tunnel.html?popoff"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    e.wait_state(&["password_needed"], 90);
    let mut v = e.view();
    let frame = v.first_frame();
    let vw: f64 = report_value("vw").expect("the page reported its width").parse().unwrap();
    let scale = f64::from(field(&frame, "w")) / vw;
    tap_at(&mut v, scale, 170.0);
    wait_record(&e, &format!("a new tab on http://127.0.0.2:{port} was closed"), 30);
    // more taps where the other tab's buttons would be: they go to the first page, never to the closed tab
    std::thread::sleep(Duration::from_millis(1500));
    tap_at(&mut v, scale, 170.0);
    std::thread::sleep(Duration::from_millis(2000));
    let r = reports();
    assert!(!r.iter().any(|x| x.starts_with("clicked")), "no input reached a new tab: {r:?}");
    assert!(!e.record().contains("the view now shows"), "{}", e.record());
    v.send("{\"close\":true}");
    let mut kept = None;
    let reason = v.until_closed(30, &mut kept);
    assert_eq!(reason, "closed_by_user");
    println!("SCENARIO popup_blocked: ok (a new tab on http://127.0.0.2:{port} was closed at once; no click reached it)");
}

fn scenario_other_origin(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::new("off", port, &format!("http://127.0.0.1:{port}/tunnel.html?off"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    std::thread::sleep(Duration::from_secs(20));
    let s = e.status();
    assert!(s.contains("\"state\":\"running\"") && s.contains("\"step\":\"portal\""), "{s}");
    assert_eq!(report_value("loaded").as_deref(), Some("offsite"), "the page on the other origin was opened: {:?}", reports());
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
    // S7: headless Chrome's box cannot be pressed by anyone: the run ends in `chrome_asked`, with the origin that asked, and Chrome is closed
    let s = e.wait_state(&["chrome_asked"], 120);
    assert!(s.contains(&format!("Chrome asked before opening the VPN client; the link came from http://127.0.0.2:{port}. Nothing was opened.")), "{s}");
    assert!(s.contains("\"live\":false") && !s.contains("Remote Desktop"), "{s}");
    assert!(sc.opened().is_empty() && sc.clients() == 0, "a frame on another origin launched nothing: {:?}", sc.opened());
    wait_no_workers(60);
    let t = Instant::now();
    let mut roots = tree(&e).0;
    while !roots.is_empty() && t.elapsed() < Duration::from_secs(6) {
        roots = tree(&e).0; // the process list shows an ended process for a moment longer
    }
    assert!(roots.is_empty(), "Chrome was closed with the run: {roots:?}");
    let o = e.cmd(&["vpn", "view", "--token", TOKEN]).output().unwrap();
    assert_eq!(o.status.code(), Some(3), "no view on a run that has ended");
    println!("SCENARIO frame_launch: ok ({s})");
}

/// Chrome processes of this test (by its folder in their command line), the processes below them that are not Chrome's own, and the
/// `SystemSettings.exe` processes of the PC: one snapshot.
fn tree(e: &Env) -> (Vec<u32>, Vec<(u32, String)>, Vec<u32>) {
    let name = e.dir.file_name().unwrap().to_str().unwrap();
    let q = format!("Get-CimInstance Win32_Process | ForEach-Object {{ \"$($_.ProcessId)|$($_.ParentProcessId)|$($_.Name)|\" + $(if ($_.CommandLine -and $_.CommandLine -like '*{name}*') {{ 1 }} else {{ 0 }}) }}");
    let o = Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    let rows: Vec<(u32, u32, String, bool)> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            (f.len() == 4).then(|| (f[0].parse().unwrap(), f[1].parse().unwrap(), f[2].to_string(), f[3] == "1"))
        })
        .collect();
    assert!(rows.len() > 20, "the process list is too short: {}", rows.len());
    let roots: Vec<u32> = rows.iter().filter(|r| r.3 && r.2.eq_ignore_ascii_case("chrome.exe")).map(|r| r.0).collect();
    let mut family = roots.clone();
    let mut others = Vec::new();
    loop {
        let before = family.len();
        for r in &rows {
            if family.contains(&r.1) && !family.contains(&r.0) {
                family.push(r.0);
                if !r.2.eq_ignore_ascii_case("chrome.exe") {
                    others.push((r.0, r.2.clone()));
                }
            }
        }
        if family.len() == before {
            break;
        }
    }
    let settings = rows.iter().filter(|r| r.2.eq_ignore_ascii_case("SystemSettings.exe")).map(|r| r.0).collect();
    (roots, others, settings)
}

/// S1: `Default` in the profile is a junction to another folder (another profile's, with a marker `Preferences`): the run refuses and
/// the marker survives, whole.
fn scenario_junction(port: u16, _sc: &Scheme) {
    let e = Env::new("junction", port, &format!("http://127.0.0.1:{port}/tunnel.html?plain"));
    let other = e.dir.join("other-profile");
    std::fs::create_dir_all(&other).unwrap();
    let marker = "{\"marker\":\"another profile\",\"autofill\":{\"profile_enabled\":true}}";
    std::fs::write(other.join("Preferences"), marker).unwrap();
    std::fs::write(other.join("keep.txt"), "keep").unwrap();
    let profile = e.dir.join("vpn-profile");
    std::fs::create_dir_all(&profile).unwrap();
    let link = profile.join("Default");
    let o = Command::new("cmd").args(["/C", "mklink", "/J", link.to_str().unwrap(), other.to_str().unwrap()]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let s = e.wait_state(&["failed"], 60);
    assert!(s.contains("a link, not followed") || s.contains("is a link"), "{s}");
    assert_eq!(std::fs::read_to_string(other.join("Preferences")).unwrap(), marker, "another profile's Preferences was touched");
    assert_eq!(std::fs::read_to_string(other.join("keep.txt")).unwrap(), "keep");
    assert!(!e.record().contains("VPN Chrome started"), "Chrome was not started on it");
    wait_no_workers(60);
    println!("SCENARIO junction: ok ({s})");
}

/// S2: Chrome is suspended (as a hung one is) and the worker is killed (by its id): Chrome and what it started are gone within 2 s, and a
/// start meanwhile does not go on.
fn scenario_kill_worker(port: u16, _sc: &Scheme) {
    reports_clear();
    let e = Env::new("kill", port, &format!("http://127.0.0.1:{port}/tunnel.html?pw"));
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    e.wait_state(&["password_needed"], 90);
    let gap = std::fs::read_to_string(e.dir.join("vpn-last-start")).unwrap();
    let worker: u32 = gap.split_whitespace().nth(3).unwrap().parse().unwrap();
    let chrome_pid: u32 = std::fs::read_to_string(e.dir.join("vpn-chrome-marker")).unwrap().split_whitespace().next().unwrap().parse().unwrap();
    assert!(chrome_pid > 0 && worker > 0);
    let (roots, _, _) = tree(&e);
    assert!(roots.contains(&chrome_pid), "Chrome runs: {roots:?}");
    // Chrome ends by itself when its debugging pipe closes, if it is running: so it is stopped (suspended) first, as a hung Chrome is; only
    // the job object can end it then
    let q = format!("Add-Type -MemberDefinition '[DllImport(\"ntdll.dll\")] public static extern int NtSuspendProcess(System.IntPtr h);' -Name Nt -Namespace W; [W.Nt]::NtSuspendProcess((Get-Process -Id {chrome_pid}).Handle)");
    let o = Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
    assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0", "cannot suspend Chrome: {} {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let t = Instant::now();
    let k = Command::new("taskkill").args(["/F", "/PID", &worker.to_string()]).output().unwrap();
    assert!(k.status.success(), "{}", String::from_utf8_lossy(&k.stderr));
    // a start while Chrome may still be going does not go on (the 10 minute wait or the marked Chrome refuses it)
    let (code, _) = e.start();
    assert_ne!(code, 0, "a start right after the kill must not go on");
    let alive = |pid: u32| String::from_utf8_lossy(&Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap().stdout).contains(&pid.to_string());
    while alive(chrome_pid) {
        assert!(t.elapsed() < Duration::from_secs(2), "Chrome (process {chrome_pid}) still runs {:?} after its worker was killed", t.elapsed());
        std::thread::sleep(Duration::from_millis(100));
    }
    let gone_at = t.elapsed();
    // every process of this Chrome: the same job ended them all; the process list may show one for a moment longer
    let mut left = Vec::new();
    while t.elapsed() < Duration::from_secs(4) {
        left = tree(&e).0;
        if left.is_empty() {
            break;
        }
    }
    if !left.is_empty() {
        let q = format!("Get-CimInstance Win32_Process -Filter \"ProcessId={}\" | ForEach-Object {{ $_.Name + ' parent ' + $_.ParentProcessId + ' ' + $_.CommandLine }}", left[0]);
        let o = Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap();
        panic!("Chrome processes left 4 s after the kill: {left:?}: {}", String::from_utf8_lossy(&o.stdout).chars().take(400).collect::<String>());
    }
    let all_gone_at = t.elapsed();
    println!("SCENARIO kill_worker: ok (worker {worker} killed; Chrome {chrome_pid} gone after {gone_at:?}, every Chrome process of the run after {all_gone_at:?}; start refused)");
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(name: *const u16, open_mode: u32, pipe_mode: u32, max: u32, out: u32, inn: u32, timeout: u32, sa: *const core::ffi::c_void) -> isize;
    fn ConnectNamedPipe(h: isize, o: *mut core::ffi::c_void) -> i32;
    fn PeekNamedPipe(h: isize, buf: *mut u8, len: u32, read: *mut u32, avail: *mut u32, left: *mut u32) -> i32;
    fn CloseHandle(h: isize) -> i32;
}

/// A pipe made by this test (a process that is not the run's worker), holding a name; it reports whether any byte reached it.
struct Squatter(isize);

impl Squatter {
    fn new(name: &str) -> Squatter {
        let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-ended name; default security; the handle is closed on drop
        let h = unsafe { CreateNamedPipeW(w.as_ptr(), 3, 1 /* PIPE_NOWAIT */, 4, 65536, 65536, 0, std::ptr::null()) };
        assert_ne!(h, -1, "the squatter's pipe {name}: {}", std::io::Error::last_os_error());
        Squatter(h)
    }

    /// Bytes waiting in the pipe.
    fn received(&self) -> u32 {
        let mut avail = 0u32;
        // SAFETY: the pipe's handle and a writable count; an error (no client yet) leaves 0
        unsafe {
            ConnectNamedPipe(self.0, std::ptr::null_mut());
            PeekNamedPipe(self.0, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut());
        }
        avail
    }
}

impl Drop for Squatter {
    fn drop(&mut self) {
        // SAFETY: the handle this struct made
        unsafe { CloseHandle(self.0) };
    }
}

/// V1: a pipe made beforehand under the name the run would have used gets nothing (and does not stop the run); a channel file that names
/// another process's pipe is refused by the viewer before it sends the token.
fn scenario_squatter(port: u16, _sc: &Scheme) {
    reports_clear();
    let e = Env::new("squat", port, &format!("http://127.0.0.1:{port}/tunnel.html?pw"));
    // the name a fixed-name helper would use: the lock's name, then `-view`
    let old_name = format!(r"\\.\pipe\{}-view", e.mutex.replace('\\', "_"));
    let squat = Squatter::new(&old_name);
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    e.wait_state(&["password_needed"], 90);
    let mut v = e.view();
    let _ = v.first_frame();
    v.send("{\"close\":true}");
    let mut kept = None;
    assert_eq!(v.until_closed(20, &mut kept), "closed_by_user");
    assert_eq!(squat.received(), 0, "the pipe made beforehand got bytes");
    // the channel file now names a pipe of another process: the viewer refuses, and sends nothing
    let hex = format!("{:032x}", u128::from(std::process::id()) * 7919);
    let other = Squatter::new(&format!(r"\\.\pipe\winhelp-vpn-view-{hex}"));
    std::fs::write(e.dir.join("vpn-view-pipe"), format!("\\\\.\\pipe\\winhelp-vpn-view-{hex}\n")).unwrap();
    std::fs::write(e.dir.join("vpn-view-token"), TOKEN).unwrap();
    let o = e.cmd(&["vpn", "view", "--token", TOKEN]).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(!o.status.success() && err.contains("not the worker's"), "{:?} {err}", o.status);
    assert_eq!(other.received(), 0, "the token reached another process's pipe");
    println!("SCENARIO squatter: ok (viewer said: {})", err.trim());
}

/// S8: a `mailto:` and an `ms-settings:` link (top-level, in a frame, and `window.open`) from the portal page start nothing: no program
/// below Chrome's processes but Chrome's own, and no new `SystemSettings.exe`.
fn scenario_probes(port: u16, sc: &Scheme) {
    sc.reset();
    reports_clear();
    let e = Env::new("probe", port, &format!("http://127.0.0.1:{port}/tunnel.html?probe"));
    let before = tree(&e).2;
    let (code, out) = e.start();
    assert_eq!(code, 0, "{out}");
    let t = Instant::now();
    while report_value("probe").as_deref() != Some("done") {
        assert!(t.elapsed() < Duration::from_secs(60), "the page never finished its probes: {:?}", reports());
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_secs(3));
    let (roots, others, after) = tree(&e);
    assert!(!roots.is_empty(), "Chrome is still running the page");
    assert!(others.is_empty(), "Chrome started other programs: {others:?}");
    assert!(after.iter().all(|p| before.contains(p)), "a new SystemSettings.exe: before {before:?} after {after:?}");
    assert!(sc.opened().is_empty());
    let s = e.status();
    assert!(s.contains("\"state\":\"running\""), "{s}");
    println!("SCENARIO probes: ok (mailto, ms-settings, frame and window.open launched nothing; {} Chrome processes, {} others, SystemSettings before {:?} after {:?})", roots.len(), others.len(), before, after);
}

/// V5: a user name, a code and a password are typed through the view; then the worker is killed (Chrome goes with it, and nothing has
/// scrubbed the profile): the profile is searched as Chrome left it, every file readable (a file that cannot be opened is a failure), and
/// again after the next `vpn status` has scrubbed it; and the autofill and crash-report switches are on Chrome's command line.
fn scenario_nolog(port: u16, _sc: &Scheme) {
    reports_clear();
    let tag = std::process::id();
    let (pw, user, code) = (format!("PW-MARK-{tag}-zq81"), format!("USER-MARK-{tag}-kd47"), format!("CODE-MARK-{tag}-vh29"));
    let e = Env::new("nolog", port, &format!("http://127.0.0.1:{port}/tunnel.html?pwslow"));
    let (c, out) = e.start();
    assert_eq!(c, 0, "{out}");
    e.wait_state(&["password_needed"], 90);
    let mut v = e.view();
    let frame = v.first_frame();
    let (w, _) = (field(&frame, "w"), field(&frame, "h"));
    let scale = f64::from(w) / report_value("vw").unwrap().parse::<f64>().unwrap();
    for (y, text) in [(30.0, &user), (80.0, &code), (130.0, &pw)] {
        v.send(&format!("{{\"tap\":[{},{}]}}", (160.0 * scale) as i64, (y * scale) as i64));
        std::thread::sleep(Duration::from_millis(500));
        v.send(&format!("{{\"text\":\"{text}\"}}"));
        std::thread::sleep(Duration::from_millis(500));
    }
    v.send("{\"key\":\"Enter\"}");
    let mut kept = None;
    assert_eq!(v.until_closed(60, &mut kept), "signed_in");
    assert!(report_value("pw").as_deref() == Some("ok") && report_value("user").as_deref() == Some("ok") && report_value("code").as_deref() == Some("ok"), "{:?}", reports());
    // Chrome's command line has the switches
    let name = e.dir.file_name().unwrap().to_str().unwrap().to_string();
    let q = format!("(Get-CimInstance Win32_Process -Filter \"Name='chrome.exe'\" | Where-Object {{ $_.CommandLine -like '*{name}*' -and $_.CommandLine -notlike '*--type=*' }} | Select-Object -First 1).CommandLine");
    let cl = String::from_utf8_lossy(&Command::new("powershell").args(["-NoProfile", "-Command", &q]).output().unwrap().stdout).to_string();
    for sw in ["--disable-crash-reporter", "--disable-breakpad", "--headless=new", "AutofillServerCommunication"] {
        assert!(cl.contains(sw), "{sw} is not on Chrome's command line: {cl}");
    }
    // the worker is killed before the page's button comes: nothing scrubs
    let worker: u32 = std::fs::read_to_string(e.dir.join("vpn-last-start")).unwrap().split_whitespace().nth(3).unwrap().parse().unwrap();
    let k = Command::new("taskkill").args(["/F", "/PID", &worker.to_string()]).output().unwrap();
    assert!(k.status.success());
    let t = Instant::now();
    loop {
        let (roots, _, _) = tree(&e);
        if roots.is_empty() {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "Chrome still runs: {roots:?}");
    }
    let needles = [pw.as_str(), user.as_str(), code.as_str()];
    let profile = e.dir.join("vpn-profile");
    assert!(profile.join("Default").join("Preferences").exists() && profile.join("Default").read_dir().unwrap().count() > 10, "the profile is as Chrome left it, not scrubbed");
    let (mut hits, mut seen, mut unreadable) = (Vec::new(), 0, Vec::new());
    // the search finds what it looks for
    let control = profile.join("control.bin");
    let utf16: Vec<u8> = pw.encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(&control, [pw.as_bytes(), b"\n", &utf16].concat()).unwrap();
    search(&profile, e.started, &needles, &mut hits, &mut 0, &mut Vec::new());
    assert_eq!(hits.len(), 2, "the control is found as bytes and as UTF-16: {hits:?}");
    std::fs::remove_file(&control).unwrap();
    hits.clear();
    search(&profile, e.started, &needles, &mut hits, &mut seen, &mut unreadable);
    println!("before the scrub: {seen} profile files, {} hits, {} unreadable", hits.len(), unreadable.len());
    assert!(seen > 30, "the search saw only {seen} files");
    assert!(unreadable.is_empty(), "files that could not be opened before the scrub: {unreadable:?}");
    assert!(hits.is_empty(), "before the scrub: {hits:?}");
    // the next `vpn status` scrubs it (the marker names the dead run's profile); then the whole folder and the temp folder
    let s = e.status();
    assert!(!e.dir.join("vpn-chrome-marker").exists(), "the profile was scrubbed: {s}");
    let (mut hits, mut seen, mut unreadable) = (Vec::new(), 0, Vec::new());
    search(&e.dir, e.started, &needles, &mut hits, &mut seen, &mut unreadable);
    search(&std::env::temp_dir(), e.started, &needles, &mut hits, &mut seen, &mut unreadable);
    println!("SCENARIO nolog: ok (after the scrub: {seen} files, {} hits, {} unreadable)", hits.len(), unreadable.len());
    assert!(hits.is_empty(), "after the scrub: {hits:?}");
    assert!(unreadable.is_empty(), "{unreadable:?}");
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
    let all: [(&str, Scenario); 13] = [("redirect", scenario_redirect), ("popup", scenario_popup_allowed), ("popoff", scenario_popup_blocked), ("full", scenario_full), ("manual", scenario_manual), ("password", scenario_password_view), ("other", scenario_other_origin), ("frame", scenario_frame_launch), ("junction", scenario_junction), ("kill", scenario_kill_worker), ("squat", scenario_squatter), ("probe", scenario_probes), ("nolog", scenario_nolog)];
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
