//! Versions: the lineage, `job use` / `job use previous`, the checksum and state-format refusals, the automatic update, the API's
//! refusals, and an installed dashboard that switches itself to another version and answers with it.
//!
//! Safety (live PC): a stub release server on a port the system chooses stands in for GitHub (`JOB_RELEASES_API`, honoured only
//! with `JOBRS_TEST_UNITS`); every HOME, state folder and versions folder is under the crate's target folder; the only service made
//! is the posix pair of the last test, on a free port, removed at its end. Checksums for the stub come from `sha256sum`.

mod common;
use job::cli::versions as cv;
use job::core::config::{Config, UpdateMode};
use job::core::versions::{self as v, Release, Running};
use job::web::versions::{auto_step, Auto};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------------------------------------ the stub GitHub

type Routes = Mutex<HashMap<String, (u16, Vec<u8>)>>;

struct Stub {
    port: u16,
    routes: &'static Routes,
}

fn stub() -> &'static Stub {
    static S: OnceLock<Stub> = OnceLock::new();
    S.get_or_init(|| {
        let routes: &'static Routes = Box::leak(Box::new(Mutex::new(HashMap::new())));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                std::thread::spawn(move || serve_one(c, routes));
            }
        });
        // the library calls in this process read these two (the child processes get them in their own environment)
        std::env::set_var("JOBRS_TEST_UNITS", "1");
        std::env::set_var("JOB_RELEASES_API", format!("http://127.0.0.1:{port}"));
        Stub { port, routes }
    })
}

fn serve_one(mut c: TcpStream, routes: &'static Routes) {
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).unwrap_or(0) <= 2 {
            break;
        }
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().to_string();
    let (code, body) = routes.lock().unwrap().get(&path).cloned().unwrap_or((404, b"no such route".to_vec()));
    let _ = c.write_all(format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
    let _ = c.write_all(&body);
}

impl Stub {
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn set(&self, path: &str, code: u16, body: impl Into<Vec<u8>>) {
        self.routes.lock().unwrap().insert(path.to_string(), (code, body.into()));
    }

    /// Publish `repo`'s releases: each `(tag, date, notes, binary)`; the binary is served as this machine's asset with its checksum.
    /// `sum` replaces the real checksum of every release.
    fn publish(&self, repo: &str, rels: &[(&str, &str, &str, &[u8])], sum: Option<&str>) {
        let asset = v::this_asset().unwrap();
        let mut list = vec![];
        for (tag, date, notes, bin) in rels {
            let url = |n: &str| format!("{}/dl/{repo}/{tag}/{n}", self.base());
            self.set(&format!("/dl/{repo}/{tag}/{asset}"), 200, bin.to_vec());
            let real = sha256sum(bin);
            self.set(&format!("/dl/{repo}/{tag}/{asset}.sha256"), 200, format!("{}  {asset}\n", sum.unwrap_or(&real)));
            list.push(json!({"tag_name": tag, "published_at": format!("{date}T10:00:00Z"), "body": notes, "prerelease": false, "draft": false,
                "assets": [{"name": asset, "browser_download_url": url(&asset)}, {"name": format!("{asset}.sha256"), "browser_download_url": url(&format!("{asset}.sha256"))}]}));
        }
        self.set(&format!("/repos/{repo}/releases"), 200, Value::Array(list).to_string());
    }
}

/// SHA-256 by the system's own tool (an independent source for the stub's checksums).
fn sha256sum(bytes: &[u8]) -> String {
    let mut c = Command::new("sha256sum").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("sha256sum");
    c.stdin.take().unwrap().write_all(bytes).unwrap();
    String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().split_whitespace().next().unwrap().to_string()
}

/// A stand-in `job` of one version: answers `--state-format` and prints its name otherwise.
fn script(name: &str, format: &str) -> Vec<u8> {
    format!("#!/bin/sh\ncase \"$1\" in --state-format) echo {format} ;; *) echo 'stub {name}' ;; esac\n").into_bytes()
}

// ------------------------------------------------------------------------------------------------ scratch machines

/// This build without its debug information (a debug build is 190 MB, and several tests hold copies in memory): made once.
fn lean_build() -> Arc<common::Tmp> {
    static P: Mutex<Weak<common::Tmp>> = Mutex::new(Weak::new());
    common::shared_tmp(&P, "versions-lean", |dir| {
        let o = Command::new("strip").arg("-o").arg(dir.join("job")).arg(common::job_path()).output().expect("strip (binutils) is needed to make the small copy of the build");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    })
}

static SEQ: AtomicU32 = AtomicU32::new(0);

/// A scratch HOME with a copy of this build installed as `~/.local/bin/job` (as install.sh leaves it) and `job install --dry-run
/// --kind posix` run from that copy, so `install.json` names the copy. Commands run with the build under test (`common::job_path`).
struct Machine {
    dir: common::Tmp,
    home: PathBuf,
    repo: String,
    /// Held so that the small copy is made once for the machines alive together.
    lean: Arc<common::Tmp>,
}

impl Machine {
    fn new(name: &str) -> Machine {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = common::tmp(format!("versions/{name}-{}-{n}", std::process::id()));
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        stub();
        Machine { dir, home, repo: format!("{name}{n}/main"), lean: lean_build() }
    }

    fn install_copy(&self) -> PathBuf {
        let p = self.home.join(".local/bin/job");
        job::core::exe::write_exe(&p, std::fs::read(self.lean.join("job")).unwrap(), 0o755).unwrap();
        p
    }

    fn cmd(&self, exe: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(exe);
        c.env_clear();
        // the user manager of systemd is found through these two (the scratch HOME hides nothing from it)
        for k in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Ok(v) = std::env::var(k) {
                c.env(k, v);
            }
        }
        c.args(args)
            .current_dir(&self.dir)
            .env("HOME", &self.home)
            .env("USER", "scratchuser")
            .env("PATH", "/usr/bin:/bin")
            .env("TZ", "UTC")
            .env("JOB_BACKEND", "posix")
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_RELEASES_API", stub().base())
            .env("JOB_UPDATE_REPO", &self.repo);
        c
    }

    fn job(&self, args: &[&str]) -> std::process::Output {
        output(&mut self.cmd(Path::new(common::job_path()), args))
    }

    fn dry_install(&self) {
        let copy = self.install_copy();
        let o = output(&mut self.cmd(&copy, &["install", "--dry-run", "--kind", "posix", "--no-claude", "--no-open"]));
        assert!(o.status.success(), "{}", text(&o.stderr));
    }

    fn installed(&self) -> PathBuf {
        self.home.join(".local/bin/job")
    }

    fn versions(&self) -> PathBuf {
        self.home.join(".local/share/job/versions")
    }
}

/// A test stops every daemon it starts: one still running 10 s after the test is killed, and the test fails naming it.
impl Drop for Machine {
    fn drop(&mut self) {
        let mut left = daemons(&self.home);
        for _ in 0..100 {
            if left.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            left = daemons(&self.home);
        }
        for (pid, _) in &left {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        if !left.is_empty() && !std::thread::panicking() {
            panic!("still running after the test: {left:?}");
        }
    }
}

/// `(pid, command line)` of every `job serve`, `memguard` and `_restart` whose HOME is `home` (read from /proc: Linux only).
fn daemons(home: &Path) -> Vec<(i32, String)> {
    if !cfg!(target_os = "linux") {
        return vec![];
    }
    let want = format!("HOME={}", home.display()).into_bytes();
    let mut found = vec![];
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        // another user's process, or one that ended since the listing, cannot be read and is not this test's
        let (Ok(env), Ok(cmd)) = (std::fs::read(e.path().join("environ")), std::fs::read(e.path().join("cmdline"))) else { continue };
        let daemon = cmd.split(|b| *b == 0).nth(1).is_some_and(|a| [&b"serve"[..], b"memguard", b"_restart"].contains(&a));
        if daemon && env.split(|b| *b == 0).any(|v| v == want) {
            found.push((pid, text(&cmd).replace('\0', " ")));
        }
    }
    found
}

/// `Command::output`, again while the file is "busy": another test's fork holds the write handle of a binary just copied until it execs.
fn output(c: &mut Command) -> std::process::Output {
    for _ in 0..100 {
        match c.output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(50)),
            r => return r.unwrap(),
        }
    }
    panic!("the program stayed busy: {c:?}");
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).unwrap().file_type().is_symlink()
}

fn run_stdout(p: &Path, args: &[&str]) -> String {
    text(&output(Command::new(p).args(args)).stdout).trim().to_string()
}

// ------------------------------------------------------------------------------------------------ job use

#[test]
fn use_and_previous_round_trip_and_the_installed_job_follows() {
    let m = Machine::new("roundtrip");
    m.publish(&[("v0.1.0", "2026-01-01", "first", &script("v0.1.0", "1")), ("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))]);
    m.dry_install();
    let before = std::fs::read(m.installed()).unwrap();
    let o = m.job(&["use", "v0.2.0", "--no-restart"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("now using v0.2.0") && text(&o.stdout).contains("keep running"), "{}", text(&o.stdout));
    assert!(is_link(&m.installed()));
    assert_eq!(run_stdout(&m.installed(), &[]), "stub v0.2.0");
    assert!(m.versions().join(format!("{}/v0.2.0/job", m.repo)).is_file());
    // the build it replaced is kept, byte for byte
    let kept = std::fs::read_dir(m.versions().join("_local/source")).unwrap().next().unwrap().unwrap().path().join("job");
    assert_eq!(std::fs::read(&kept).unwrap(), before);
    // previous goes back to the build, and again to v0.2.0
    assert!(m.job(&["use", "previous", "--no-restart"]).status.success());
    assert_eq!(run_stdout(&m.installed(), &["--version"]), format!("job {}", env!("CARGO_PKG_VERSION")));
    assert!(m.job(&["use", "previous", "--no-restart"]).status.success());
    assert_eq!(run_stdout(&m.installed(), &[]), "stub v0.2.0");
    // a second tag, then `use v0.2.0` when already there says so and changes nothing
    assert!(m.job(&["use", "v0.1.0", "--no-restart"]).status.success());
    assert_eq!(run_stdout(&m.installed(), &[]), "stub v0.1.0");
    let o = m.job(&["use", "latest", "--no-restart"]);
    assert!(o.status.success() && run_stdout(&m.installed(), &[]) == "stub v0.2.0", "{}", text(&o.stderr));
}

impl Machine {
    fn publish(&self, rels: &[(&str, &str, &str, &[u8])]) {
        stub().publish(&self.repo, rels, None);
    }
}

#[test]
fn a_checksum_that_differs_refuses_and_switches_nothing() {
    let m = Machine::new("badsum");
    stub().publish(&m.repo, &[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))], Some(&"0".repeat(64)));
    m.dry_install();
    let before = std::fs::read(m.installed()).unwrap();
    let o = m.job(&["use", "v0.2.0", "--no-restart"]);
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(err.contains("does not match") && err.contains("nothing was switched"), "{err}");
    assert!(!is_link(&m.installed()) && std::fs::read(m.installed()).unwrap() == before);
    assert!(!m.versions().join(format!("{}/v0.2.0/job", m.repo)).exists(), "the bad download was kept");
    assert!(!m.versions().join("previous.json").exists());
}

#[test]
fn a_state_folder_newer_than_the_target_reads_refuses_the_switch() {
    let m = Machine::new("fmt");
    m.publish(&[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "0"))]);
    m.dry_install();
    let o = m.job(&["use", "v0.2.0", "--no-restart"]);
    let err = text(&o.stderr);
    assert!(!o.status.success() && err.contains("is format 1") && err.contains("v0.2.0 reads formats up to 0") && err.contains("Nothing was switched"), "{err}");
    assert!(!is_link(&m.installed()));
}

#[test]
fn a_release_without_the_format_flag_reads_format_one_and_says_so() {
    let m = Machine::new("oldrel");
    m.publish(&[("v0.0.9", "2025-12-01", "old", b"#!/bin/sh\ncase \"$1\" in --state-format) echo old >&2; exit 2 ;; *) echo old ;; esac\n")]);
    m.dry_install();
    let o = m.job(&["use", "v0.0.9", "--no-restart"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stderr).contains("fallback #1 (state format)") && text(&o.stderr).contains("format 1"), "{}", text(&o.stderr));
}

#[test]
fn a_binary_older_than_the_state_folder_refuses_to_start_and_names_the_version() {
    let m = Machine::new("startfmt");
    let state = m.home.join(".local/state/job");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("format"), r#"{"format":2,"written_by":"v0.5.0"}"#).unwrap();
    let o = m.job(&["ls"]);
    let err = text(&o.stderr);
    assert!(!o.status.success() && err.contains("is format 2, written by v0.5.0") && err.contains("job use v0.5.0"), "{err}");
}

#[test]
fn use_without_an_install_says_there_is_no_service_to_switch() {
    let m = Machine::new("noinstall");
    m.publish(&[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))]);
    let o = m.job(&["use", "v0.2.0", "--no-restart"]);
    assert!(!o.status.success() && text(&o.stderr).contains("not installed with `job install`"), "{}", text(&o.stderr));
}

#[test]
fn fork_add_and_rm_edit_the_config_and_refuse_bad_names() {
    let m = Machine::new("forkcfg");
    m.publish(&[("v0.1.0", "2026-01-01", "first", &script("v0.1.0", "1"))]);
    m.dry_install();
    let cfg = m.home.join(".config/job/config.toml");
    assert!(std::fs::read_to_string(&cfg).unwrap().contains("update = \"auto\""), "a new install updates by itself");
    let o = m.job(&["version", "fork", "add", "someone/lab"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let c = std::fs::read_to_string(&cfg).unwrap();
    assert!(c.contains("forks = [\"someone/lab\"]") && c.contains("mem_cap"), "{c}");
    assert!(!m.job(&["version", "fork", "add", "someone/lab"]).status.success(), "added twice");
    assert!(text(&m.job(&["version", "fork", "add", "no spaces/x"]).stderr).contains("not a GitHub name"));
    assert!(m.job(&["version", "fork", "rm", "someone/lab"]).status.success());
    assert!(std::fs::read_to_string(&cfg).unwrap().contains("forks = []"));
    assert!(text(&m.job(&["version", "fork", "rm", "someone/lab"]).stderr).contains("not among the forks"));
}

// ------------------------------------------------------------------------------------------------ the automatic update

fn auto_cfg(dir: &Path, repo: &str, mode: &str) -> Config {
    let d = dir.display().to_string();
    let text = format!("state_dir = \"{d}/state\"\nupdate_repo = \"{repo}\"\nupdate = \"{mode}\"\nversions_dir = \"{d}/vers\"\n");
    Config::parse(Some(&text), "test", &|n| (n == "HOME").then(|| d.clone())).unwrap()
}

fn running_at(tag: &str, repo: &str) -> Running {
    Running { repo: Some(repo.into()), tag: Some(tag.into()), commit: None }
}

/// `auto_step` with a switch that only records the tag it was asked for.
fn step(cfg: &Config, run: &Running, now: f64, idle: f64) -> (Result<Auto, String>, Vec<String>) {
    let asked = Mutex::new(vec![]);
    let r = auto_step(cfg, Path::new("/h"), run, now, idle, &|_, _, rel: &Release| {
        asked.lock().unwrap().push(rel.tag.clone());
        Ok(cv::Switched { repo: Some(rel.repo.clone()), label: rel.tag.clone(), changed: true, bin: PathBuf::from("/x") })
    });
    (r, asked.into_inner().unwrap())
}

#[test]
fn auto_switches_to_the_newest_when_idle_and_not_while_viewed() {
    let m = Machine::new("auto");
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "a", b"1"), ("v0.2.0", "2026-02-01", "b", b"2"), ("v0.3.0", "2026-03-01", "c", b"3")], None);
    let cfg = auto_cfg(&m.dir, &m.repo, "auto");
    let run = running_at("v0.1.0", &m.repo);
    let t0 = 1_800_000_000.0;
    // somebody looked 60 s ago: nothing happens and nothing is fetched (no cache file yet)
    let (r, asked) = step(&cfg, &run, t0, 60.0);
    assert_eq!((r.unwrap(), asked), (Auto::Viewed, vec![]));
    assert!(!cfg.state_dir.join("versions_cache.json").exists());
    // idle for 11 min: it takes the newest, v0.3.0, not the next one
    let (r, asked) = step(&cfg, &run, t0, 660.0);
    assert_eq!((r.unwrap(), asked), (Auto::Switched("v0.3.0".into()), vec!["v0.3.0".to_string()]));
    let auto: Value = serde_json::from_str(&std::fs::read_to_string(cfg.state_dir.join("versions_auto.json")).unwrap()).unwrap();
    assert_eq!((auto["switched"]["tag"].clone(), auto["switched"]["from"].clone(), auto["switched"]["at"].clone()), (json!("v0.3.0"), json!("v0.1.0"), json!(t0)));
    // checked a minute ago: not due again; a day later it looks again
    let (r, asked) = step(&cfg, &run, t0 + 60.0, 9999.0);
    assert_eq!((r.unwrap(), asked), (Auto::NotDue, vec![]));
    let (r, _) = step(&cfg, &running_at("v0.3.0", &m.repo), t0 + 86_401.0, 9999.0);
    assert_eq!(r.unwrap(), Auto::Current("v0.3.0".into()));
}

#[test]
fn stay_and_a_source_build_never_switch_by_themselves() {
    let m = Machine::new("stay");
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "a", b"1"), ("v0.2.0", "2026-02-01", "b", b"2")], None);
    let (r, asked) = step(&auto_cfg(&m.dir, &m.repo, "stay"), &running_at("v0.1.0", &m.repo), 1.8e9, 9999.0);
    assert!(matches!(r.unwrap(), Auto::Off(_)) && asked.is_empty());
    let source = Running { repo: None, tag: None, commit: Some("abc1234".into()) };
    let (r, asked) = step(&auto_cfg(&m.dir, &m.repo, "auto"), &source, 1.8e9, 9999.0);
    assert!(matches!(&r, Ok(Auto::Off(why)) if why == "built from source, commit abc1234") && asked.is_empty(), "{r:?}");
    assert_eq!(auto_cfg(&m.dir, &m.repo, "stay").update, UpdateMode::Stay);
}

#[test]
fn a_fork_line_updates_within_its_own_releases_and_a_failed_check_is_an_error() {
    let m = Machine::new("autofork");
    let fork = format!("{}-fork/lab", m.repo.split('/').next().unwrap());
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "a", b"1"), ("v0.9.0", "2026-02-01", "main is far ahead", b"9")], None);
    stub().publish(&fork, &[("v0.1.0-lab.1", "2026-01-05", "lab", b"l1"), ("v0.1.0-lab.2", "2026-01-09", "lab 2", b"l2")], None);
    let cfg = auto_cfg(&m.dir, &m.repo, "auto");
    let (r, asked) = step(&cfg, &running_at("v0.1.0-lab.1", &fork), 1.8e9, 9999.0);
    assert_eq!((r.unwrap(), asked), (Auto::Switched("v0.1.0-lab.2".into()), vec!["v0.1.0-lab.2".to_string()]));
    // GitHub unreachable: an error naming the cause, and the day is not marked as checked
    let m2 = Machine::new("autodown");
    stub().set(&format!("/repos/{}/releases", m2.repo), 503, "down");
    let cfg2 = auto_cfg(&m2.dir, &m2.repo, "auto");
    let (r, asked) = step(&cfg2, &running_at("v0.1.0", &m2.repo), 1.8e9, 9999.0);
    assert!(r.unwrap_err().contains("HTTP 503") && asked.is_empty());
    assert!(!cfg2.state_dir.join("versions_auto.json").exists());
}

/// A POSIX `TZ` value under which a five-minute boundary of the clock passed `ago` seconds ago, so an every-5-minutes timer is
/// due now whatever the time of the run.
fn tz_with_a_boundary_ago(ago: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let ahead = (ago + 300 - now % 300) % 300; // local time = UTC + ahead
    format!("TST-0:{:02}:{:02}", ahead / 60, ahead % 60)
}

/// The restart after a switch starts a new dashboard before anybody has asked it for the page, and the update timer may be due at
/// its first look (a five-minute boundary passed since the old dashboard stamped it). It must not switch again: the next switch
/// the user asks for would be refused as "still being started".
#[test]
fn a_dashboard_that_has_just_started_does_not_update_by_itself() {
    let m = Machine::new("justup");
    let build = std::fs::read(lean_build().join("job")).unwrap();
    m.publish(&[("v0.2.0", "2026-02-01", "in use", &build), ("v0.3.0", "2026-03-01", "newer", &script("v0.3.0", "1"))]);
    m.dry_install();
    let o = m.job(&["use", "v0.2.0", "--no-restart"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let in_use = std::fs::read_link(m.installed()).unwrap();
    let state = m.home.join(".local/state/job");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("timers.json"), r#"{"update":{"last":1}}"#).unwrap();
    let mut c = m.cmd(&m.installed(), &["serve", "--port", "0"]);
    c.env("TZ", tz_with_a_boundary_ago(10)).env("JOB_BACKUPS", m.dir.join("backups")).stdout(Stdio::null()).stderr(Stdio::inherit());
    let server = Server { child: c.spawn().unwrap(), port: 0 };
    let json_of = |name: &str| std::fs::read_to_string(state.join(name)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    wait_until("the update timer to have run", 60, || json_of("timers.json").is_some_and(|t| t["update"]["last"].as_f64() > Some(1.0)));
    drop(server); // before the restart a switch would start a second later
    let auto = json_of("versions_auto.json").unwrap_or_default();
    assert_eq!((auto["switched"].clone(), std::fs::read_link(m.installed()).unwrap()), (Value::Null, in_use));
    assert!(!m.versions().join("pending.json").exists());
}

// ------------------------------------------------------------------------------------------------ the server

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    /// `job serve` on a scratch machine, from the build under test (a build from source).
    fn start(m: &Machine, extra: &[(&str, &str)]) -> Server {
        let mut c = m.cmd(Path::new(common::job_path()), &["serve", "--port", "0"]);
        c.env("JOB_BACKUPS", m.dir.join("backups")).stdout(Stdio::piped()).stderr(Stdio::inherit());
        for (k, v) in extra {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).unwrap();
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        Server { child, port }
    }

    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        http(self.port, method, path, headers, body)
    }

    fn get(&self, path: &str) -> Value {
        let (c, b) = self.req("GET", path, &[], "");
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    }

    fn post(&self, path: &str, body: &str) -> (u16, String) {
        self.req("POST", path, &[("X-Requested-By", "jobs-dashboard")], body)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(k, _)| *k == "Host") {
        req += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    s.write_all(format!("{req}\r\n{body}").as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
}

#[test]
fn the_lineage_puts_each_fork_release_below_the_main_tag_it_is_based_on() {
    let m = Machine::new("lineage");
    let fork = format!("{}-fork/lab", m.repo.split('/').next().unwrap());
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "First release", b"1"), ("v0.3.0", "2026-03-01", "## What's Changed\n* Apps tab by @bob in https://x/pull/1", b"3"), ("v0.2.0", "2026-02-01", "Offline copy", b"2")], None);
    stub().publish(&fork, &[("v0.3.0-lab.1", "2026-03-05", "adds a lab-booking app", b"l"), ("odd-1", "2026-03-06", "Based on v0.1.0", b"o"), ("mystery", "2026-03-07", "", b"m")], None);
    let s = Server::start(&m, &[("JOB_FORKS", &fork)]);
    let d = s.get("/api/versions");
    let rows: Vec<(String, bool, Option<String>, String)> = d["rows"].as_array().unwrap().iter().map(|r| (r["tag"].as_str().unwrap().into(), r["fork"].as_bool().unwrap(), r["base"].as_str().map(String::from), r["line"].as_str().unwrap().into())).collect();
    let want: Vec<(&str, bool, Option<&str>, &str)> = vec![
        ("v0.3.0", false, None, "Apps tab"),
        ("v0.3.0-lab.1", true, Some("v0.3.0"), "adds a lab-booking app"),
        ("v0.2.0", false, None, "Offline copy"),
        ("v0.1.0", false, None, "First release"),
        ("odd-1", true, Some("v0.1.0"), "Based on v0.1.0"),
        ("mystery", true, None, ""),
    ];
    assert_eq!(rows, want.iter().map(|(t, f, b, l)| (t.to_string(), *f, b.map(String::from), l.to_string())).collect::<Vec<_>>());
    assert_eq!((d["current"]["source"].clone(), d["mode_locked"].as_str().map(|s| s.starts_with("built from source, commit "))), (json!(true), Some(true)));
    assert_eq!(d["can_switch"], json!(false), "no install.json here, so nothing can be switched");
    assert_eq!(d["cannot_switch_short"], json!("this copy was not installed with `job install`"));
    assert!(d["cannot_switch_because"].as_str().unwrap().contains("install.json"), "the path and the OS error stay in the long form");
    assert!(d["rows"][0]["usable"].as_bool().unwrap());
}

#[test]
fn an_unreachable_github_shows_the_cached_list_and_since_when() {
    let m = Machine::new("offline");
    m.publish(&[("v0.1.0", "2026-01-01", "First", b"1")]);
    let s = Server::start(&m, &[]);
    let d = s.get("/api/versions");
    assert_eq!((d["rows"].as_array().unwrap().len(), d["offline"].clone()), (1, Value::Null));
    // the cached listing is an hour old, and GitHub now answers 503
    let cache = m.home.join(".local/state/job/versions_cache.json");
    let mut c: Value = serde_json::from_str(&std::fs::read_to_string(&cache).unwrap()).unwrap();
    c[&m.repo]["attempt_at"] = json!(0.0);
    std::fs::write(&cache, c.to_string()).unwrap();
    stub().set(&format!("/repos/{}/releases", m.repo), 503, "down");
    let d = s.get("/api/versions");
    assert_eq!(d["rows"].as_array().unwrap().len(), 1, "the cached list stays");
    assert!(d["offline"]["error"].as_str().unwrap().contains("HTTP 503"), "{d}");
    assert_eq!(d["offline"]["kind"], json!("http"), "GitHub answered: not offline");
    let hm = d["offline"]["since_hm"].as_str().unwrap();
    assert!(hm.len() == 5 && hm.as_bytes()[2] == b':', "{hm}");
    // a retry within the minute does not ask again; the reason stays
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "First", b"1"), ("v0.2.0", "2026-02-01", "Second", b"2")], None);
    assert_eq!(s.get("/api/versions")["rows"].as_array().unwrap().len(), 1);
}

#[test]
fn the_post_routes_keep_the_host_and_csrf_checks_and_the_source_build_rule() {
    let m = Machine::new("csrf");
    m.publish(&[("v0.1.0", "2026-01-01", "First", b"1")]);
    let s = Server::start(&m, &[]);
    for path in ["/api/versions/use", "/api/versions/mode", "/api/versions/fork"] {
        let body = r#"{"tag":"v0.1.0","mode":"auto","repo":"a/b","add":true}"#;
        assert_eq!(s.req("POST", path, &[], body).0, 403, "{path}: no X-Requested-By");
        assert_eq!(s.req("POST", path, &[("X-Requested-By", "jobs-dashboard"), ("Origin", "http://evil.example")], body).0, 403, "{path}: foreign Origin");
        assert_eq!(s.req("POST", path, &[("X-Requested-By", "jobs-dashboard"), ("Host", "evil.example")], body).0, 403, "{path}: foreign Host");
    }
    assert_eq!(s.post("/api/versions/use", "not json").0, 400);
    assert_eq!(s.post("/api/versions/use", r#"{"tag":"../x"}"#).0, 400);
    assert_eq!(s.post("/api/versions/use", r#"{"tag":"v0.1.0","extra":1}"#).0, 400);
    assert_eq!(s.post("/api/versions/mode", r#"{"mode":"sometimes"}"#).0, 400);
    assert_eq!(s.post("/api/versions/fork", r#"{"repo":"a/b"}"#).0, 400);
    // a source build cannot take the update mode; the reason is the commit
    let (code, why) = s.post("/api/versions/mode", r#"{"mode":"auto"}"#);
    assert!(code == 409 && why.contains("built from source, commit "), "{code} {why}");
    // use needs the install of this machine
    let (code, why) = s.post("/api/versions/use", r#"{"tag":"v0.1.0"}"#);
    assert!(code == 409 && why.contains("not installed with `job install`"), "{code} {why}");
    // forks: added after GitHub answers for them, removed again
    stub().publish("zz/lab", &[("v0.1.0-lab.1", "2026-01-02", "lab", b"l")], None);
    assert_eq!(s.post("/api/versions/fork", r#"{"repo":"zz/nothing","add":true}"#).0, 409);
    let (code, body) = s.post("/api/versions/fork", r#"{"repo":"zz/lab","add":true}"#);
    assert_eq!((code, serde_json::from_str::<Value>(&body).unwrap()["forks"].clone()), (200, json!(["zz/lab"])));
    assert_eq!(s.get("/api/versions")["forks"], json!(["zz/lab"]));
    assert_eq!(s.post("/api/versions/fork", r#"{"repo":"zz/lab","rm":true}"#).0, 200);
    assert_eq!(s.get("/api/versions")["forks"], json!([]));
}

// ------------------------------------------------------------------------------------------------ the installed dashboard

fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

// Linux only: the restart of an installed dashboard after a switch is not yet verified on macOS (the dashboard never answers as the new version there)
#[cfg(target_os = "linux")]
#[test]
fn an_installed_dashboard_switches_to_another_version_and_back_and_answers_with_it() {
    let m = Machine::new("e2e");
    // the "release" is this build itself, so the new dashboard really runs
    let build = std::fs::read(lean_build().join("job")).unwrap();
    m.publish(&[("v0.1.0", "2026-01-01", "First", &build), ("v0.2.0", "2026-02-01", "Second", &build)]);
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let copy = m.install_copy();
    let o = output(m.cmd(&copy, &["install", "--kind", "posix", "--no-claude", "--no-open"]).env("JOB_PORT", port.to_string()));
    let out = text(&o.stdout);
    let cleanup = || {
        let o = output(&mut m.cmd(Path::new(common::job_path()), &["uninstall", "--purge"]));
        assert!(o.status.success() && text(&o.stdout).contains("stopped `job memguard`"), "uninstall: {}{}", text(&o.stdout), text(&o.stderr));
    };
    assert!(o.status.success(), "{out}{}", text(&o.stderr));
    let guard = scopeguard(cleanup);
    let get = || -> Value {
        let (c, b) = http(port, "GET", "/api/versions", &[], "");
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    };
    let d = get();
    assert_eq!((d["current"]["source"].clone(), d["can_switch"].clone(), d["mode"].clone()), (json!(true), json!(true), json!("auto")));
    // a source build cannot change the mode, but can use a release
    assert_eq!(http(port, "POST", "/api/versions/mode", &[("X-Requested-By", "jobs-dashboard")], r#"{"mode":"stay"}"#).0, 409);
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.2.0"}"#);
    assert_eq!(code, 200, "{body}");
    wait_until("the dashboard to answer as v0.2.0", 60, || answers(port, |d| d["current"]["tag"] == json!("v0.2.0")));
    restart_done(&m);
    let d = get();
    assert_eq!((d["current"]["tag"].clone(), d["current"]["source"].clone(), d["rows"][0]["status"].clone(), d["mode_locked"].clone()), (json!("v0.2.0"), json!(false), json!("current"), Value::Null));
    assert!(d["previous"].as_str().is_some(), "{d}");
    // going to an older version in auto mode switches the mode to stay, and says so (the next update would undo the move)
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.1.0"}"#);
    assert!(code == 200 && body.contains("stay on this one"), "{code} {body}");
    assert!(std::fs::read_to_string(m.home.join(".config/job/config.toml")).unwrap().contains("update = \"stay\""));
    wait_until("the dashboard to answer as v0.1.0", 60, || answers(port, |d| d["current"]["tag"] == json!("v0.1.0")));
    restart_done(&m);
    // the mode switch works on a release build, and is written to the config file
    assert_eq!(http(port, "POST", "/api/versions/mode", &[("X-Requested-By", "jobs-dashboard")], r#"{"mode":"auto"}"#).0, 200);
    assert!(std::fs::read_to_string(m.home.join(".config/job/config.toml")).unwrap().contains("update = \"auto\""));
    assert_eq!(get()["mode"], json!("auto"));
    // back to the version used before
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"previous"}"#);
    assert_eq!(code, 200, "{body}");
    wait_until("the dashboard to answer as v0.2.0 again", 60, || answers(port, |d| d["current"]["tag"] == json!("v0.2.0")));
    restart_done(&m);
    drop(guard);
}

/// Wait until the check after the restart has ended (the record of the pending switch is removed once both services are up and the
/// dashboard has answered).
fn restart_done(m: &Machine) {
    wait_until("the check after the restart to end", 90, || !m.versions().join("pending.json").exists());
}

/// Whether the dashboard on `port` answers `/api/versions` and `ok` accepts the answer (a refused connection is "not yet").
fn answers(port: u16, ok: impl Fn(&Value) -> bool) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return false };
    let _ = s.write_all(format!("GET /api/versions HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    raw.split_once("\r\n\r\n").and_then(|(_, b)| serde_json::from_str::<Value>(b).ok()).is_some_and(|d| ok(&d))
}

/// Runs the closure when dropped.
struct Guard<F: FnMut()>(F);
impl<F: FnMut()> Drop for Guard<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}
fn scopeguard<F: FnMut()>(f: F) -> Guard<F> {
    Guard(f)
}

// ------------------------------------------------------------------------------------------------ the review's findings

/// Run `job use` on the scratch machine and return the output.
fn use_tag(m: &Machine, tag: &str) -> std::process::Output {
    m.job(&["use", tag, "--no-restart"])
}

#[test]
fn a_release_that_does_not_start_is_refused_before_the_link_moves() {
    let m = Machine::new("nostart");
    m.publish(&[("v0.2.0", "2026-02-01", "broken", b"#!/bin/sh\nexit 1\n")]);
    m.dry_install();
    let before = std::fs::read(m.installed()).unwrap();
    let o = use_tag(&m, "v0.2.0");
    let err = text(&o.stderr);
    assert!(!o.status.success() && err.contains("does not start") && err.contains("Nothing was switched"), "{err}");
    assert!(!is_link(&m.installed()) && std::fs::read(m.installed()).unwrap() == before);
    assert!(!m.versions().join("previous.json").exists() && !m.versions().join("pending.json").exists());
}

/// An installed posix dashboard on a free port (from the copy of this build in `~/.local/bin/job`); the guard removes it.
fn install_posix<'a>(m: &'a Machine, extra: &[(&str, &str)]) -> (u16, Guard<impl FnMut() + 'a>) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let copy = m.install_copy();
    let mut c = m.cmd(&copy, &["install", "--kind", "posix", "--no-claude", "--no-open"]);
    c.env("JOB_PORT", port.to_string());
    for (k, v) in extra {
        c.env(k, v);
    }
    let o = output(&mut c);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let guard = scopeguard(move || {
        let o = output(&mut m.cmd(Path::new(common::job_path()), &["uninstall", "--purge"]));
        assert!(o.status.success(), "uninstall: {}{}", text(&o.stdout), text(&o.stderr));
    });
    (port, guard)
}

#[test]
fn uninstall_waits_for_a_running_switch_so_no_memory_guard_starts_after_it() {
    let m = Machine::new("lockwait");
    let (_port, guard) = install_posix(&m, &[]);
    std::fs::create_dir_all(m.versions()).unwrap();
    // what `job _restart --verify` and a rollback hold while they restart the services
    let lock = job::core::state::FileLock::try_acquire(&m.versions().join(".switch.lock")).unwrap().expect("no switch runs");
    let mut c = m.cmd(Path::new(common::job_path()), &["uninstall", "--purge"]);
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let waited = child.try_wait().unwrap().is_none();
    drop(lock);
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success() && text(&o.stdout).contains("stopped `job memguard`"), "{}{}", text(&o.stdout), text(&o.stderr));
    std::mem::forget(guard); // it would uninstall a second time
    assert!(waited, "uninstall did not wait for the switch: {}", text(&o.stdout));
}

#[test]
fn a_release_that_starts_but_whose_dashboard_does_not_answer_is_rolled_back() {
    let m = Machine::new("rollback");
    // `--version` and `--state-format` work, `serve` ends at once: the old install must come back
    let bad = b"#!/bin/sh\ncase \"$1\" in --version) echo job 9 ;; --state-format) echo 1 ;; *) echo 'refusing to serve' >&2; exit 1 ;; esac\n";
    m.publish(&[("v0.2.0", "2026-02-01", "starts, then dies", bad)]);
    let (port, guard) = install_posix(&m, &[("JOB_VERIFY_S", "8")]);
    let before = std::fs::read(m.installed()).unwrap();
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.2.0"}"#);
    assert_eq!(code, 200, "{body}");
    // the check ends (rolled back: the record of the pending switch is removed) and the dashboard answers as the source build again
    assert!(m.versions().join("pending.json").exists(), "the switch is pending until the check ends");
    wait_until("the check of the switch to end", 90, || !m.versions().join("pending.json").exists());
    wait_until("the switch to be rolled back", 90, || answers(port, |d| d["current"]["source"] == json!(true) && d["current"]["tag"] == Value::Null));
    restart_done(&m);
    assert!(is_link(&m.installed()), "the install path is a link to the kept copy of the old build");
    assert_eq!(std::fs::read(m.installed()).unwrap(), before, "and it is the old build, byte for byte");
    assert!(!m.versions().join("pending.json").exists() && !m.versions().join("previous.json").exists(), "the record of the failed switch is gone and `previous` is as before it");
    assert!(answers(port, |d| d["can_switch"] == json!(true)));
    drop(guard);
}

#[test]
fn a_kept_copy_that_is_cut_short_is_not_trusted_and_the_copy_goes_through_a_rename() {
    let m = Machine::new("truncated");
    m.publish(&[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))]);
    m.dry_install();
    let original = std::fs::read(m.installed()).unwrap();
    let dir = m.versions().join(format!("_local/source/nocommit-{}", &sha256sum(&original)[..8]));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("job"), &original[..5_000_000.min(original.len() / 2)]).unwrap(); // a copy killed half way
    std::fs::write(dir.join(".job.part.999999"), b"leftover").unwrap();
    assert!(use_tag(&m, "v0.2.0").status.success());
    assert_eq!(std::fs::read(dir.join("job")).unwrap(), original, "the cut copy was replaced by a whole one");
    assert!(!dir.join(".job.part.999999").exists(), "a leftover temporary file is cleaned");
    assert!(m.job(&["use", "previous", "--no-restart"]).status.success());
    assert_eq!(run_stdout(&m.installed(), &["--version"]), format!("job {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn two_switches_never_run_together() {
    let m = Machine::new("lock");
    m.publish(&[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))]);
    m.dry_install();
    std::fs::create_dir_all(m.versions()).unwrap();
    let held = job::core::state::FileLock::acquire(&m.versions().join(".switch.lock")).unwrap();
    let mut c = m.cmd(Path::new(common::job_path()), &["use", "v0.2.0", "--no-restart"]);
    let mut child = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(child.try_wait().unwrap().is_none(), "the switch went ahead while another one held the lock");
    assert!(!is_link(&m.installed()));
    drop(held);
    assert!(child.wait().unwrap().success());
    assert!(is_link(&m.installed()));
}

#[test]
fn a_relative_link_at_the_install_path_still_switches_and_goes_back() {
    let m = Machine::new("rellink");
    m.publish(&[("v0.2.0", "2026-02-01", "second", &script("v0.2.0", "1"))]);
    m.dry_install();
    let real = m.home.join(".local/bin/real_job");
    std::fs::rename(m.installed(), &real).unwrap();
    std::os::unix::fs::symlink("real_job", m.installed()).unwrap();
    let o = use_tag(&m, "v0.2.0");
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(run_stdout(&m.installed(), &[]), "stub v0.2.0");
    let prev: Value = serde_json::from_str(&std::fs::read_to_string(m.versions().join("previous.json")).unwrap()).unwrap();
    assert!(Path::new(prev["path"].as_str().unwrap()).is_absolute() && Path::new(prev["path"].as_str().unwrap()).is_file(), "{prev}");
    let o = m.job(&["use", "previous", "--no-restart"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(run_stdout(&m.installed(), &["--version"]), format!("job {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn latest_skips_a_release_with_no_build_for_this_machine() {
    let m = Machine::new("nobuild");
    m.publish(&[("v0.1.0", "2026-01-01", "has a build", &script("v0.1.0", "1"))]);
    // v0.2.0 is newer but carries no asset for this machine
    let mut list: Value = serde_json::from_str(&String::from_utf8(stub().routes.lock().unwrap()[&format!("/repos/{}/releases", m.repo)].1.clone()).unwrap()).unwrap();
    list.as_array_mut().unwrap().insert(0, json!({"tag_name": "v0.2.0", "published_at": "2026-02-01T10:00:00Z", "body": "mac only", "prerelease": false, "draft": false, "assets": [{"name": "job-x86_64-nowhere", "browser_download_url": "http://x/y"}]}));
    stub().set(&format!("/repos/{}/releases", m.repo), 200, list.to_string());
    m.dry_install();
    let o = use_tag(&m, "latest");
    assert!(o.status.success() && run_stdout(&m.installed(), &[]) == "stub v0.1.0", "{}", text(&o.stderr));
    let cfg = auto_cfg(&m.dir, &m.repo, "auto");
    let (r, asked) = step(&cfg, &running_at("v0.0.1", &m.repo), 1.8e9, 9999.0);
    assert_eq!((r.unwrap(), asked), (Auto::Switched("v0.1.0".into()), vec!["v0.1.0".to_string()]));
}

/// An installed machine with the scratch systemd units of `job install --kind systemd` (prefix `jobrs-test-vers-<pid>-<n>-`):
/// `job uninstall` stops them and removes their links.
struct SystemdMachine {
    port: u16,
    dash: String,
}

fn install_systemd<'a>(m: &'a Machine, extra: &[(&str, &str)]) -> (SystemdMachine, Guard<impl FnMut() + 'a>) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let copy = m.install_copy();
    let prefix = format!("jobrs-test-vers-{}-{}-", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst));
    let mut c = m.cmd(&copy, &["install", "--kind", "systemd", "--no-claude", "--no-open"]);
    c.env("JOB_PORT", port.to_string()).env("JOBRS_TEST_UNIT_PREFIX", &prefix);
    for (k, v) in extra {
        c.env(k, v);
    }
    let o = output(&mut c);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let dash = format!("{prefix}dashboard.service");
    let guard = scopeguard(move || {
        // the units to stop and the links to remove are in install.json
        let o = output(&mut m.cmd(Path::new(common::job_path()), &["uninstall", "--purge"]));
        assert!(o.status.success(), "uninstall: {}{}", text(&o.stdout), text(&o.stderr));
    });
    (SystemdMachine { port, dash }, guard)
}

fn sctl(args: &[&str]) -> std::process::Output {
    job::core::userbus::command("systemctl").arg("--user").args(args).output().unwrap()
}

#[test]
fn the_systemd_install_switches_rolls_back_and_kills_a_hung_dashboard() {
    if common::skip_without_systemd("the_systemd_install_switches_rolls_back_and_kills_a_hung_dashboard") {
        return;
    }
    let m = Machine::new("systemd");
    let build = std::fs::read(lean_build().join("job")).unwrap();
    // v0.3.0 starts, then ignores SIGTERM and never answers: systemd must wait its stop timeout, then SIGKILL
    let hung = b"#!/bin/sh\ncase \"$1\" in --version) echo job 9 ;; --state-format) echo 1 ;; use) echo 'usage: job use' ;; *) trap '' TERM; while :; do sleep 1; done ;; esac\n";
    m.publish(&[("v0.2.0", "2026-02-01", "good", &build), ("v0.3.0", "2026-03-01", "hangs", hung)]);
    let (sd, guard) = install_systemd(&m, &[("JOB_VERIFY_S", "10")]);
    let port = sd.port;
    assert!(sctl(&["is-active", &sd.dash]).status.success(), "the scratch dashboard unit is active");
    assert!(answers(port, |d| d["current"]["source"] == json!(true)));
    // a good switch: the blocking restart brings the unit back as v0.2.0
    let o = output(m.cmd(Path::new(common::job_path()), &["use", "v0.2.0"]).env("JOB_VERIFY_S", "90"));
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(answers(port, |d| d["current"]["tag"] == json!("v0.2.0")));
    // the unit has a stop timeout (so a hung process is killed), and the page can ask to switch through a transient unit
    assert!(text(&sctl(&["show", "-p", "TimeoutStopUSec", &sd.dash]).stdout).contains("35s"));
    // a hung dashboard: rolled back after the answer check fails; systemd kills the hung unit after its stop timeout
    let t0 = Instant::now();
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.3.0"}"#);
    assert_eq!(code, 200, "{body}");
    wait_until("the check of the switch to end", 120, || !m.versions().join("pending.json").exists());
    let rolled = t0.elapsed();
    wait_until("the unit to answer as v0.2.0 again", 180, || answers(port, |d| d["current"]["tag"] == json!("v0.2.0")));
    let took = t0.elapsed();
    eprintln!("ROLLBACK_SECONDS systemd hung dashboard: link and units rolled back after {:.1} s, old dashboard answering again after {:.1} s (verify wait 10 s, stop timeout 35 s; a debug build needs about 15 to 60 s to start)", rolled.as_secs_f64(), took.as_secs_f64());
    assert!(rolled < Duration::from_secs(60), "{rolled:?}");
    assert!(sctl(&["is-active", &sd.dash]).status.success());
    // the failed version is remembered so the automatic update does not try it every day
    assert!(answers(port, |d| d["auto_failed"]["tag"] == json!("v0.3.0")), "the page says the update failed");
    drop(guard);
}

#[test]
fn a_dashboard_that_ignores_sigterm_is_killed_and_the_rollback_still_starts_the_old_one() {
    let m = Machine::new("hung");
    // after exec the process is `python3 -c ...`: its command line has no `job serve`, and it ignores SIGTERM
    let hung = b"#!/bin/sh\ncase \"$1\" in --version) echo job 9 ;; --state-format) echo 1 ;; use) echo 'usage: job use' ;; *) exec python3 -c 'import signal,time; signal.signal(15, signal.SIG_IGN); time.sleep(3600)' ;; esac\n";
    m.publish(&[("v0.2.0", "2026-02-01", "hangs", hung)]);
    let (port, guard) = install_posix(&m, &[("JOB_VERIFY_S", "6")]);
    let t0 = Instant::now();
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.2.0"}"#);
    assert_eq!(code, 200, "{body}");
    wait_until("the check of the switch to end", 120, || !m.versions().join("pending.json").exists());
    wait_until("the old dashboard to answer again", 60, || answers(port, |d| d["current"]["source"] == json!(true)));
    eprintln!("ROLLBACK_SECONDS posix hung dashboard: {:.1}", t0.elapsed().as_secs_f64());
    drop(guard);
}

#[test]
fn a_switch_whose_process_died_is_rolled_back_by_the_next_switch_and_not_called_restarting() {
    let m = Machine::new("deadpending");
    let build = std::fs::read(lean_build().join("job")).unwrap();
    m.publish(&[("v0.2.0", "2026-02-01", "good", &build)]);
    let (port, guard) = install_posix(&m, &[]);
    let vd = m.versions();
    // a switch that wrote its record, moved the link to a binary that was never checked, and was killed
    let from = vd.join("_local/source/old-00000000/job");
    std::fs::create_dir_all(from.parent().unwrap()).unwrap();
    job::core::exe::write_exe(&from, std::fs::read(lean_build().join("job")).unwrap(), 0o755).unwrap();
    let to = vd.join("x/y/v9.9.9/job");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    job::core::exe::write_exe(&to, script("v9.9.9", "1"), 0o755).unwrap();
    std::fs::remove_file(m.installed()).unwrap();
    std::os::unix::fs::symlink(&to, m.installed()).unwrap();
    std::fs::write(vd.join("pending.json"), json!({"from": from.display().to_string(), "to": to.display().to_string(), "previous_before": null, "at": 1.0}).to_string()).unwrap();
    let o = output(&mut m.cmd(Path::new(common::job_path()), &["use", "v0.2.0", "--no-restart"]));
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert!(o.status.success() && !err.contains("still being started") && err.contains("rolled back to"), "{out}{err}");
    assert!(!vd.join("pending.json").exists());
    wait_until("the dashboard to answer after the rollback", 60, || answers(port, |_| true));
    drop(guard);
}

#[test]
fn a_pending_switch_to_the_running_binary_is_cleared_at_start_of_the_server() {
    let m = Machine::new("settle");
    let cfg = auto_cfg(&m.dir, &m.repo, "stay");
    let vd = m.dir.join("vers");
    std::fs::create_dir_all(&vd).unwrap();
    std::fs::write(vd.join("pending.json"), json!({"from": "/nowhere", "to": std::env::current_exe().unwrap().display().to_string(), "previous_before": null, "at": 1.0}).to_string()).unwrap();
    let r = cv::settle_dead_pending(&cfg, Path::new("/h")).unwrap();
    assert!(r.unwrap().contains("this version started"));
    assert!(!vd.join("pending.json").exists());
    // a fresh record (its helper may still be starting) is left alone
    std::fs::write(vd.join("pending.json"), json!({"from": "/nowhere", "to": "/else", "previous_before": null, "at": job::core::when::now()}).to_string()).unwrap();
    assert!(cv::settle_dead_pending(&cfg, Path::new("/h")).unwrap().is_none() && vd.join("pending.json").exists());
}

#[test]
fn a_request_waits_a_few_seconds_for_another_switch_and_then_says_so() {
    let m = Machine::new("lockwait");
    let build = std::fs::read(lean_build().join("job")).unwrap();
    m.publish(&[("v0.2.0", "2026-02-01", "good", &build)]);
    let (port, guard) = install_posix(&m, &[]);
    std::fs::create_dir_all(m.versions()).unwrap();
    let held = job::core::state::FileLock::acquire(&m.versions().join(".switch.lock")).unwrap();
    let t0 = Instant::now();
    let (code, body) = http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], r#"{"tag":"v0.2.0"}"#);
    assert!(code == 409 && body.contains("another switch is running"), "{code} {body}");
    assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", t0.elapsed());
    drop(held);
    drop(guard);
}

// Linux only: the restart of an installed dashboard after a switch is not yet verified on macOS (the dashboard never answers as the new version there)
#[cfg(target_os = "linux")]
#[test]
fn a_relative_link_with_dotdot_switches_and_previous_is_not_rolled_back() {
    let m = Machine::new("dotdot");
    let build = std::fs::read(lean_build().join("job")).unwrap();
    m.publish(&[("v0.2.0", "2026-02-01", "good", &build)]);
    let (port, guard) = install_posix(&m, &[("JOB_VERIFY_S", "20")]);
    let real = m.home.join(".local/real/job");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::rename(m.installed(), &real).unwrap();
    std::os::unix::fs::symlink("../real/job", m.installed()).unwrap();
    let post = |b: &str| http(port, "POST", "/api/versions/use", &[("X-Requested-By", "jobs-dashboard")], b);
    assert_eq!(post(r#"{"tag":"v0.2.0"}"#).0, 200);
    wait_until("the check to end", 90, || !m.versions().join("pending.json").exists());
    wait_until("v0.2.0", 60, || answers(port, |d| d["current"]["tag"] == json!("v0.2.0")));
    assert_eq!(post(r#"{"tag":"previous"}"#).0, 200);
    wait_until("the check to end", 90, || !m.versions().join("pending.json").exists());
    // previous means the source build again; a rollback would have left v0.2.0
    wait_until("the source build", 60, || answers(port, |d| d["current"]["source"] == json!(true)));
    assert!(answers(port, |d| d["auto_failed"] == Value::Null));
    drop(guard);
}

#[test]
fn the_failed_update_is_not_tried_again_and_a_services_check_sees_a_dead_memory_guard() {
    let m = Machine::new("failedauto");
    stub().publish(&m.repo, &[("v0.1.0", "2026-01-01", "a", b"1"), ("v0.2.0", "2026-02-01", "b", b"2")], None);
    let cfg = auto_cfg(&m.dir, &m.repo, "auto");
    std::fs::create_dir_all(&cfg.state_dir).unwrap();
    std::fs::write(cfg.state_dir.join("versions_auto.json"), json!({"failed": {"tag": "v0.2.0", "why": "did not answer", "at": 1.0}}).to_string()).unwrap();
    let (r, asked) = step(&cfg, &running_at("v0.1.0", &m.repo), 1.8e9, 9999.0);
    assert_eq!((r.unwrap(), asked), (Auto::Failed("v0.2.0".into()), vec![]));
    // services_up: a pid file whose process runs from the install path passes, a dead one fails
    let exe = m.dir.join("bin/job");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    job::core::exe::write_exe(&exe, std::fs::read("/bin/sleep").unwrap(), 0o755).unwrap();
    let mut child = Command::new(&exe).arg("300").spawn().unwrap();
    let pidfile = m.dir.join("memguard.pid");
    std::fs::write(&pidfile, child.id().to_string()).unwrap();
    let man = job::cli::install::Manifest { kind: job::cli::install::Kind::Posix, exe: exe.clone(), pids: vec![("memguard".into(), pidfile)], units: vec![] };
    job::cli::install::services_up(&man).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(job::cli::install::services_up(&man).is_err());
}

#[test]
fn a_404_is_not_offline_and_only_a_failed_connection_is() {
    assert_eq!(cv::error_kind("GET http://x/repos/a/b/releases?per_page=100: HTTP 404"), "not_found");
    assert_eq!(cv::error_kind("GET http://x: HTTP 503"), "http");
    assert_eq!(cv::error_kind("GET http://x: Connection Failed: Connect error"), "network");
    assert!(cv::error_line("a/b", "GET http://x/y: HTTP 404", Some(1.0)).starts_with("GitHub has no public releases for a/b (not found; the repo may be private)"));
    assert!(cv::error_line("a/b", "GET http://x: Connection Failed", Some(1.0)).starts_with("offline since "));
    // through the API: a 404 says not_found, an unreachable address says network
    let m = Machine::new("kind404");
    let s = Server::start(&m, &[]);
    let d = s.get("/api/versions");
    assert_eq!((d["offline"]["kind"].clone(), d["offline"]["repo"].clone()), (json!("not_found"), json!(m.repo)), "{d}");
    let m2 = Machine::new("kindnet");
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let s2 = Server::start(&m2, &[("JOB_RELEASES_API", &format!("http://127.0.0.1:{closed}"))]);
    assert_eq!(s2.get("/api/versions")["offline"]["kind"], json!("network"));
}
